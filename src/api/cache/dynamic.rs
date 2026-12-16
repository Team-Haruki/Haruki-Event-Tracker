use super::keys::{base_key_with_room, gzip_key};
use super::l2::{L2CombinedRead, L2EncodedRead};
use super::singleflight::Operation;
use super::{
    ApiCache, ApiError, CacheOptions, CacheRequest, CacheWriteContext, CachedJson, cache_status,
    check_cached_bytes,
};
use crate::api::http_cache::strong_etag;
use crate::api::stats::{CACHE_STATS, incr};
use axum::http::HeaderValue;
use bytes::Bytes;
use flate2::{Compression, write::GzEncoder};
use std::fmt::Write as _;
use std::future::Future;
use std::io::Write;

/// Payloads at or above this size are gzipped on a blocking thread so large
/// batch responses don't stall the async worker.
const GZIP_SPAWN_BLOCKING_THRESHOLD: usize = 32 * 1024;
/// The ETag the web cache-header layer would compute for these wire bytes.
/// Batch (cloud) values never pass that layer, so they aren't digested.
pub(super) fn etag_for(options: CacheOptions, wire_bytes: &Bytes) -> Option<HeaderValue> {
    (!options.is_batch).then(|| strong_etag(wire_bytes))
}

fn record_control_hit() {
    incr(&CACHE_STATS.l1_control_hit);
}

fn record_dirty_bypass() {
    incr(&CACHE_STATS.dirty_bypass);
    tracing::debug!(cache_status = "dirty_bypass", "api cache dirty bypass");
}

fn record_l1_hit(options: CacheOptions) {
    incr(&CACHE_STATS.l1_hit);
    if options.is_batch {
        incr(&CACHE_STATS.batch_l1_hit);
    }
}

fn record_l2_hit(options: CacheOptions) {
    incr(&CACHE_STATS.l2_hit);
    if options.is_batch {
        incr(&CACHE_STATS.batch_l2_hit);
    }
}

fn record_l2_miss(options: CacheOptions) {
    incr(&CACHE_STATS.l2_miss);
    if options.is_batch {
        incr(&CACHE_STATS.batch_miss);
    }
    tracing::debug!(
        cache_status = cache_status(options, "l2_miss"),
        "api cache miss"
    );
}

fn record_l2_not_found() {
    incr(&CACHE_STATS.l2_not_found);
    tracing::debug!(cache_status = "l2_not_found", "api cache negative hit");
}

pub(super) fn gzip_bytes(bytes: &[u8], level: u32) -> Result<Bytes, ApiError> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(level.min(9)));
    encoder.write_all(bytes).map_err(|err| {
        tracing::warn!(%err, "gzip encode error");
        ApiError::ServiceUnavailable("gzip encode error".into())
    })?;
    encoder.finish().map(Bytes::from).map_err(|err| {
        tracing::warn!(%err, "gzip finish error");
        ApiError::ServiceUnavailable("gzip encode error".into())
    })
}

impl ApiCache {
    pub(super) async fn get_encoded_bytes_with_options<Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        fetch: Fut,
        options: CacheOptions,
    ) -> Result<CachedJson, ApiError>
    where
        Fut: Future<Output = Result<Bytes, ApiError>>,
    {
        if ttl_secs == 0 {
            return self.encode_response(fetch.await?, None, options).await;
        }
        let request = CacheRequest {
            server,
            event_id,
            suffix: &suffix,
            ttl_secs,
            options,
        };
        // Reuse the control key's prefix and allocation for both value probes.
        let mut key = base_key_with_room(server, event_id, suffix.len() + 26);
        let base_len = key.len();
        key.push_str(":control");
        let Some(control) = self.l1.get_control(&key) else {
            // The miss path nests Redis and the caller's entire query future.
            // Keep it out of the enclosing leaderboard future on hot hits.
            return Box::pin(self.get_encoded_without_l1_control(request, key, fetch)).await;
        };
        record_control_hit();
        if control.dirty {
            return Box::pin(self.fetch_dirty(request, control.epoch, fetch)).await;
        }
        key.truncate(base_len);
        let _ = write!(key, ":v{}:{suffix}", control.epoch);
        if !options.identity_only {
            let len = key.len();
            key.push_str(":gz");
            if let Some(value) = self.l1.get_value(&key) {
                record_l1_hit(request.options);
                tracing::debug!(
                    cache_status = cache_status(request.options, "l1_gzip_hit"),
                    "api cache L1 gzip hit"
                );
                return Ok(CachedJson::gzip(value.bytes)
                    .at_epoch(Some(control.epoch))
                    .with_etag(value.etag));
            }
            key.truncate(len);
        }
        if let Some(value) = self.l1.get_value(&key) {
            record_l1_hit(request.options);
            tracing::debug!(
                cache_status = cache_status(request.options, "l1_hit"),
                "api cache L1 hit"
            );
            if request.options.identity_only || value.bytes.len() < self.cfg.precompress_min_bytes {
                return Ok(CachedJson::identity(value.bytes).at_epoch(Some(control.epoch)));
            }
            return self
                .encode_response(
                    value.bytes,
                    Some(&request.write_context(control.epoch, key)),
                    request.options,
                )
                .await;
        }
        Box::pin(self.singleflight.run(
            request.flight_key(control.epoch, true),
            Operation::Lookup,
            request.options,
            async {
                let gzip = (!options.identity_only).then(|| gzip_key(&key));
                let read = self.read_l2_encoded(&key, gzip.as_deref()).await;
                self.resolve_l2_encoded(request, control.epoch, key, read, fetch)
                    .await
            },
        ))
        .await
    }

    pub(super) async fn resolve_l2_encoded<Fut>(
        &self,
        request: CacheRequest<'_>,
        epoch: i64,
        key: String,
        read: Result<L2EncodedRead, redis::RedisError>,
        fetch: Fut,
    ) -> Result<CachedJson, ApiError>
    where
        Fut: Future<Output = Result<Bytes, ApiError>>,
    {
        match read {
            Ok(L2EncodedRead::Gzip(bytes)) => {
                record_l2_hit(request.options);
                tracing::debug!(
                    cache_status = cache_status(request.options, "l2_gzip_hit"),
                    "api cache L2 gzip hit"
                );
                let etag = etag_for(request.options, &bytes);
                self.store_l1_tagged(
                    gzip_key(&key),
                    bytes.clone(),
                    request.epoch_life(),
                    etag.clone(),
                );
                Ok(CachedJson::gzip(bytes)
                    .at_epoch(Some(epoch))
                    .with_etag(etag))
            }
            Ok(L2EncodedRead::Identity(bytes))
                if check_cached_bytes(request.options, &bytes).is_some() =>
            {
                record_l2_hit(request.options);
                tracing::debug!(
                    cache_status = cache_status(request.options, "l2_hit"),
                    "api cache L2 hit"
                );
                self.store_l1_value(key.clone(), bytes.clone(), request.epoch_life());
                self.encode_response(
                    bytes,
                    Some(&request.write_context(epoch, key)),
                    request.options,
                )
                .await
            }
            Ok(L2EncodedRead::NotFound) => {
                record_l2_not_found();
                Err(ApiError::NotFound)
            }
            Ok(L2EncodedRead::Identity(_) | L2EncodedRead::Miss) => {
                record_l2_miss(request.options);
                self.fetch_and_maybe_cache_encoded(
                    fetch,
                    request.write_context(epoch, key),
                    request.options,
                )
                .await
            }
            Err(err) => {
                incr(&CACHE_STATS.l2_timeout);
                tracing::warn!(%err, "api cache encoded read failed");
                self.encode_response(fetch.await?, None, request.options)
                    .await
            }
        }
    }

    async fn get_encoded_without_l1_control<Fut>(
        &self,
        request: CacheRequest<'_>,
        control_key: String,
        fetch: Fut,
    ) -> Result<CachedJson, ApiError>
    where
        Fut: Future<Output = Result<Bytes, ApiError>>,
    {
        self.singleflight
            .run(
                request.flight_key(-1, true),
                Operation::Lookup,
                request.options,
                async {
                    let read = self
                        .read_l2_combined(request.server, request.event_id, request.suffix)
                        .await;
                    self.resolve_l2_combined_encoded(request, control_key, read, fetch)
                        .await
                },
            )
            .await
    }

    async fn resolve_l2_combined_encoded<Fut>(
        &self,
        request: CacheRequest<'_>,
        control_key: String,
        read: Result<L2CombinedRead, redis::RedisError>,
        fetch: Fut,
    ) -> Result<CachedJson, ApiError>
    where
        Fut: Future<Output = Result<Bytes, ApiError>>,
    {
        match read {
            Ok(L2CombinedRead::Dirty { epoch }) => {
                self.store_l1_control(control_key, epoch, true);
                self.fetch_dirty(request, epoch, fetch).await
            }
            Ok(L2CombinedRead::Clean { epoch, value }) => {
                self.store_l1_control(control_key, epoch, false);
                self.resolve_l2_encoded(request, epoch, request.value_key(epoch), Ok(value), fetch)
                    .await
            }
            Err(err) => {
                incr(&CACHE_STATS.l2_timeout);
                tracing::warn!(%err, "api cache combined read failed");
                self.encode_response(fetch.await?, None, request.options)
                    .await
            }
        }
    }

    async fn fetch_dirty<Fut>(
        &self,
        request: CacheRequest<'_>,
        epoch: i64,
        fetch: Fut,
    ) -> Result<CachedJson, ApiError>
    where
        Fut: Future<Output = Result<Bytes, ApiError>>,
    {
        record_dirty_bypass();
        let options = request.options;
        self.singleflight
            .run(
                request.flight_key(epoch, false),
                Operation::DirtyFetch,
                options,
                async { self.encode_response(fetch.await?, None, options).await },
            )
            .await
    }

    async fn fetch_and_maybe_cache_encoded<Fut>(
        &self,
        fetch: Fut,
        ctx: CacheWriteContext,
        options: CacheOptions,
    ) -> Result<CachedJson, ApiError>
    where
        Fut: Future<Output = Result<Bytes, ApiError>>,
    {
        let result = fetch.await;
        if matches!(result, Err(ApiError::NotFound)) {
            if self.cfg.negative_ttl_secs > 0 {
                match self
                    .write_l2_if_clean(
                        &ctx,
                        &ctx.negative_key,
                        Bytes::from_static(b"1"),
                        self.cfg.negative_ttl_secs,
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(err) => tracing::warn!(%err, "api cache negative write failed"),
                }
            }
            return result.map(CachedJson::identity);
        }

        let bytes = result?;
        if bytes.len() > options.max_value_bytes {
            if options.is_batch {
                incr(&CACHE_STATS.batch_too_large);
            }
            tracing::debug!(
                cache_status = if options.is_batch {
                    "batch_too_large"
                } else {
                    "too_large"
                },
                bytes = bytes.len(),
                max = options.max_value_bytes,
                "api cache value too large"
            );
            return self.encode_response(bytes, None, options).await;
        }

        let mut encoded = self
            .encode_response(bytes.clone(), Some(&ctx), options)
            .await?;
        match self
            .write_l2_if_clean(&ctx, &ctx.value_key, bytes.clone(), ctx.ttl_secs)
            .await
        {
            Ok(true) => {
                self.store_l1_value(ctx.value_key.clone(), bytes, ctx.life());
            }
            // A rejected write means the event went dirty or moved on while
            // this fetch ran, so the bytes can't be vouched for as `ctx.epoch`.
            Ok(false) => encoded.epoch = None,
            Err(err) => {
                encoded.epoch = None;
                tracing::warn!(%err, "api cache write failed");
            }
        }
        Ok(encoded)
    }

    async fn encode_response(
        &self,
        bytes: Bytes,
        write_context: Option<&CacheWriteContext>,
        options: CacheOptions,
    ) -> Result<CachedJson, ApiError> {
        let epoch = write_context.map(|ctx| ctx.epoch);
        if options.identity_only || bytes.len() < self.cfg.precompress_min_bytes {
            return Ok(CachedJson::identity(bytes).at_epoch(epoch));
        }
        let (gzip, etag) = self.gzip_response_bytes(bytes, options).await?;
        if let Some(ctx) = write_context {
            match self
                .write_l2_if_clean(ctx, &gzip_key(&ctx.value_key), gzip.clone(), ctx.ttl_secs)
                .await
            {
                Ok(true) => self.store_l1_tagged(
                    gzip_key(&ctx.value_key),
                    gzip.clone(),
                    ctx.life(),
                    etag.clone(),
                ),
                Ok(false) => {}
                Err(err) => tracing::warn!(%err, "api cache gzip write failed"),
            }
        }
        Ok(CachedJson::gzip(gzip).at_epoch(epoch).with_etag(etag))
    }

    /// Gzips a response body and, for web values, digests its ETag in the
    /// same (blocking, for large bodies) step: both happen once per cache
    /// generation instead of once per request.
    async fn gzip_response_bytes(
        &self,
        bytes: Bytes,
        options: CacheOptions,
    ) -> Result<(Bytes, Option<HeaderValue>), ApiError> {
        let level = self.cfg.gzip_level;
        let inline = bytes.len() < GZIP_SPAWN_BLOCKING_THRESHOLD;
        let encode = move || {
            let gzip = gzip_bytes(&bytes, level)?;
            let etag = etag_for(options, &gzip);
            Ok((gzip, etag))
        };
        if inline {
            return encode();
        }
        tokio::task::spawn_blocking(encode).await.map_err(|err| {
            tracing::warn!(%err, "gzip blocking task failed");
            ApiError::ServiceUnavailable("gzip encode error".into())
        })?
    }
}
