//! API cache entry points. Static keys have a bounded lifetime independent
//! of the event epoch. All other requests share the dynamic read/write path.

mod dynamic;
mod keys;
mod l1;
mod l2;
mod singleflight;
#[cfg(test)]
mod tests;

pub use self::keys::{
    batch_rank_suffix, rank_suffix, user_suffix, wb_batch_rank_suffix, wb_rank_suffix,
};
use self::keys::{
    dirty_flight_key, gzip_flight_key, gzip_lookup_flight_key, lookup_flight_key, negative_key,
    static_lookup_flight_key, static_value_key, value_key,
};
use self::l1::{L1Cache, L1Life};
use self::l2::{CacheConnections, L2ValueRead};
use self::singleflight::{Operation, SingleFlight};
pub use crate::api::cached_json::{ByteSpan, CachedJson, CachedJsonEncoding};
use crate::api::error::ApiError;
use crate::api::stats::{CACHE_STATS, incr};
pub use crate::cache_epoch::{abort_event_update, begin_event_update, finish_event_update};
use crate::config::ApiCacheConfig;
use bytes::Bytes;
use redis::aio::ConnectionManager;
use serde::{Serialize, de::DeserializeOwned};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct ApiCache {
    conns: Arc<CacheConnections>,
    cfg: ApiCacheConfig,
    l1: L1Cache,
    singleflight: SingleFlight,
}

#[derive(Clone, Copy)]
pub enum CacheTtl {
    LatestRank,
    TraceRank,
    BatchTraceRank,
    UserData,
    ReplayOverview,
}

impl ApiCache {
    pub fn new(conns: Vec<ConnectionManager>, cfg: ApiCacheConfig) -> Self {
        let cache = Self::unstarted(conns, cfg);
        cache
            .l1
            .spawn_sweeper(Duration::from_millis(cache.cfg.local_sweep_interval_ms));
        cache
    }

    pub(crate) fn sweeper(&self) -> Option<impl Future<Output = ()> + Send + 'static + use<>> {
        self.l1
            .sweeper(Duration::from_millis(self.cfg.local_sweep_interval_ms))
    }

    pub(crate) fn unstarted(conns: Vec<ConnectionManager>, cfg: ApiCacheConfig) -> Self {
        let l1 = L1Cache::new(cfg.local_max_entries, cfg.local_max_bytes);
        Self {
            conns: Arc::new(CacheConnections::new(conns)),
            l1,
            cfg,
            singleflight: SingleFlight::default(),
        }
    }

    pub fn ttl(&self, ttl: CacheTtl) -> u64 {
        let endpoint_ttl = match ttl {
            CacheTtl::LatestRank => self.cfg.latest_rank_ttl_secs,
            CacheTtl::TraceRank => self.cfg.trace_rank_ttl_secs,
            CacheTtl::BatchTraceRank => self.cfg.batch_trace_rank_ttl_secs,
            CacheTtl::UserData => self.cfg.user_data_ttl_secs,
            CacheTtl::ReplayOverview => self.cfg.replay_overview_ttl_secs,
        };
        if endpoint_ttl == 0 {
            self.cfg.default_ttl_secs
        } else {
            endpoint_ttl
        }
    }

    #[tracing::instrument(skip(self, fetch), fields(server, event_id, suffix))]
    pub async fn get_or_fetch<T, Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        fetch: Fut,
    ) -> Result<T, ApiError>
    where
        T: Serialize + DeserializeOwned,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        let fetch_bytes = async move {
            let value = fetch.await?;
            encode_json_bytes(&value)
        };
        let bytes = self
            .get_or_fetch_bytes_with_options(
                server,
                event_id,
                suffix,
                ttl_secs,
                fetch_bytes,
                CacheOptions {
                    max_value_bytes: self.cfg.max_value_bytes,
                    is_batch: false,
                    identity_only: false,
                    check: CachedCheck::Validate(validate_json_bytes::<T>),
                },
            )
            .await?;
        sonic_rs::from_slice::<T>(&bytes).map_err(|err| {
            tracing::warn!(%err, "api cache decoded invalid JSON bytes");
            ApiError::ServiceUnavailable("api cache decode failed".into())
        })
    }

    #[tracing::instrument(skip(self, fetch), fields(server, event_id, suffix))]
    pub async fn get_or_fetch_static<T, Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        fetch: Fut,
    ) -> Result<T, ApiError>
    where
        T: Serialize + DeserializeOwned,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        let fetch_bytes = async move {
            let value = fetch.await?;
            encode_json_bytes(&value)
        };
        let bytes = self
            .get_or_fetch_static_bytes(
                server,
                event_id,
                suffix,
                ttl_secs,
                fetch_bytes,
                CacheOptions {
                    max_value_bytes: self.cfg.batch_max_value_bytes,
                    is_batch: false,
                    identity_only: false,
                    check: CachedCheck::Validate(validate_json_bytes::<T>),
                },
            )
            .await?
            .bytes;
        sonic_rs::from_slice::<T>(&bytes).map_err(|err| {
            tracing::warn!(%err, "api cache decoded invalid static JSON bytes");
            ApiError::ServiceUnavailable("api cache decode failed".into())
        })
    }

    #[tracing::instrument(skip(self, fetch), fields(server, event_id, suffix))]
    pub async fn get_or_fetch_json_bytes<T, Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        fetch: Fut,
    ) -> Result<Bytes, ApiError>
    where
        T: Serialize,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        let fetch_bytes = async move {
            let value = fetch.await?;
            encode_json_bytes(&value)
        };
        self.get_or_fetch_bytes(server, event_id, suffix, ttl_secs, fetch_bytes)
            .await
    }

    #[tracing::instrument(skip(self, fetch), fields(server, event_id, suffix))]
    pub async fn get_or_fetch_static_json_bytes<T, Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        fetch: Fut,
    ) -> Result<Bytes, ApiError>
    where
        T: Serialize,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        self.get_or_fetch_static_json_bytes_checked(server, event_id, suffix, ttl_secs, None, fetch)
            .await
    }

    /// Like [`Self::get_or_fetch_static_json_bytes`], treating an L2 value
    /// that fails `validate` as a miss. Callers that consume the bytes
    /// without decoding them into `T` pass a check cheaper than a full
    /// typed decode.
    pub async fn get_or_fetch_static_json_bytes_checked<T, Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        validate: Option<fn(&Bytes) -> bool>,
        fetch: Fut,
    ) -> Result<Bytes, ApiError>
    where
        T: Serialize,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        let fetch_bytes = async move {
            let value = fetch.await?;
            encode_json_bytes(&value)
        };
        self.get_or_fetch_static_bytes(
            server,
            event_id,
            suffix,
            ttl_secs,
            fetch_bytes,
            CacheOptions {
                max_value_bytes: self.cfg.batch_max_value_bytes,
                is_batch: false,
                identity_only: false,
                check: validate.map_or(CachedCheck::None, CachedCheck::Validate),
            },
        )
        .await
        .map(|cached| cached.bytes)
    }

    /// Like [`Self::get_or_fetch_static_json_bytes_checked`], with a
    /// `locate` that both validates a value and finds the byte range its
    /// consumer slices out. It runs once when a value enters L1 (fresh
    /// encode or L2 hit); L1 hits carry the range along, so the hot path
    /// never rescans the payload. `None` from `locate` rejects an L2 value
    /// as a miss; on a fresh encode it degrades to [`ByteSpan::Unknown`].
    pub async fn get_or_fetch_static_json_located<T, Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        locate: fn(&Bytes) -> Option<ByteSpan>,
        fetch: Fut,
    ) -> Result<CachedJson, ApiError>
    where
        T: Serialize,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        let fetch_bytes = async move {
            let value = fetch.await?;
            encode_json_bytes(&value)
        };
        self.get_or_fetch_static_bytes(
            server,
            event_id,
            suffix,
            ttl_secs,
            fetch_bytes,
            CacheOptions {
                max_value_bytes: self.cfg.batch_max_value_bytes,
                is_batch: false,
                identity_only: false,
                check: CachedCheck::Locate(locate),
            },
        )
        .await
    }

    #[tracing::instrument(skip(self, fetch), fields(server, event_id, suffix, prefer_gzip))]
    pub async fn get_or_fetch_encoded_json<T, Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        prefer_gzip: bool,
        fetch: Fut,
    ) -> Result<CachedJson, ApiError>
    where
        T: Serialize,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        let identity_only = !prefer_gzip || !self.cfg.precompress_gzip_enabled;
        let fetch_bytes = async move {
            let value = fetch.await?;
            encode_json_bytes(&value)
        };
        let mut response = self
            .get_encoded_bytes_with_options(
                server,
                event_id,
                suffix,
                ttl_secs,
                fetch_bytes,
                CacheOptions {
                    max_value_bytes: self.cfg.max_value_bytes,
                    is_batch: false,
                    identity_only,
                    check: CachedCheck::None,
                },
            )
            .await?;
        if identity_only {
            response.epoch = None;
        }
        Ok(response)
    }

    pub(crate) async fn get_or_fetch_versioned<T, Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        fetch: Fut,
    ) -> Result<(T, Option<i64>), ApiError>
    where
        T: Serialize + DeserializeOwned,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        let cached = self
            .get_encoded_bytes_with_options(
                server,
                event_id,
                suffix,
                ttl_secs,
                async move { encode_json_bytes(&fetch.await?) },
                CacheOptions {
                    max_value_bytes: self.cfg.max_value_bytes,
                    is_batch: false,
                    identity_only: true,
                    check: CachedCheck::Validate(validate_json_bytes::<T>),
                },
            )
            .await?;
        let value = sonic_rs::from_slice(&cached.bytes).map_err(|err| {
            tracing::warn!(%err, "api cache decoded invalid JSON bytes");
            ApiError::ServiceUnavailable("api cache decode failed".into())
        })?;
        Ok((value, cached.epoch))
    }

    #[tracing::instrument(skip(self, fetch), fields(server, event_id, suffix, prefer_gzip))]
    pub async fn get_or_fetch_batch_encoded_json<Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        prefer_gzip: bool,
        fetch: Fut,
    ) -> Result<CachedJson, ApiError>
    where
        Fut: Future<Output = Result<Bytes, ApiError>>,
    {
        let identity_only = !prefer_gzip || !self.cfg.precompress_gzip_enabled;
        let options = CacheOptions {
            max_value_bytes: self.cfg.batch_max_value_bytes,
            is_batch: true,
            identity_only,
            check: CachedCheck::None,
        };
        let mut response = self
            .get_encoded_bytes_with_options(server, event_id, suffix, ttl_secs, fetch, options)
            .await?;
        if identity_only {
            response.epoch = None;
        }
        Ok(response)
    }

    async fn get_or_fetch_bytes<Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        fetch: Fut,
    ) -> Result<Bytes, ApiError>
    where
        Fut: Future<Output = Result<Bytes, ApiError>>,
    {
        self.get_or_fetch_bytes_with_options(
            server,
            event_id,
            suffix,
            ttl_secs,
            fetch,
            CacheOptions {
                max_value_bytes: self.cfg.max_value_bytes,
                is_batch: false,
                identity_only: false,
                check: CachedCheck::None,
            },
        )
        .await
    }

    async fn get_or_fetch_static_bytes<Fut>(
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
            let bytes = fetch.await?;
            let span = locate_fresh_bytes(options, &bytes);
            return Ok(CachedJson::identity(bytes).with_span(span));
        }
        let key = static_value_key(server, event_id, &suffix);
        // L1 entries are validated (and located) on the way in, so hits
        // skip re-validation — it would re-parse the payload.
        if let Some(value) = self.l1.get_value(&key) {
            incr(&CACHE_STATS.l1_hit);
            tracing::debug!(cache_status = "static_l1_hit", "api static cache L1 hit");
            return Ok(CachedJson::identity(value.bytes).with_span(value.span));
        }

        self.singleflight
            .run(
                static_lookup_flight_key(server, event_id, &suffix),
                Operation::Lookup,
                options,
                async {
                    match self.read_l2_value(&key).await {
                        Ok(L2ValueRead::Hit {
                            bytes,
                            remaining_ms,
                        }) => {
                            if let Some(span) = check_cached_bytes(options, &bytes) {
                                incr(&CACHE_STATS.l2_hit);
                                tracing::debug!(
                                    cache_status = "static_l2_hit",
                                    "api static cache L2 hit"
                                );
                                self.store_l1_located(
                                    key,
                                    bytes.clone(),
                                    L1Life::Static {
                                        ttl_secs,
                                        remaining_ms,
                                    },
                                    span,
                                );
                                Ok(CachedJson::identity(bytes).with_span(span))
                            } else {
                                tracing::warn!(
                                    cache_status = "static_l2_invalid",
                                    "api static cache L2 invalid"
                                );
                                self.fetch_and_maybe_cache_static_bytes(
                                    fetch, key, ttl_secs, options,
                                )
                                .await
                            }
                        }
                        Ok(L2ValueRead::Miss | L2ValueRead::NotFound) => {
                            incr(&CACHE_STATS.l2_miss);
                            tracing::debug!(
                                cache_status = "static_l2_miss",
                                "api static cache miss"
                            );
                            self.fetch_and_maybe_cache_static_bytes(fetch, key, ttl_secs, options)
                                .await
                        }
                        Err(err) => {
                            incr(&CACHE_STATS.l2_timeout);
                            tracing::warn!(%err, "api static cache read failed");
                            let bytes = fetch.await?;
                            let span = locate_fresh_bytes(options, &bytes);
                            Ok(CachedJson::identity(bytes).with_span(span))
                        }
                    }
                },
            )
            .await
    }

    async fn get_or_fetch_bytes_with_options<Fut>(
        &self,
        server: &str,
        event_id: i64,
        suffix: String,
        ttl_secs: u64,
        fetch: Fut,
        options: CacheOptions,
    ) -> Result<Bytes, ApiError>
    where
        Fut: Future<Output = Result<Bytes, ApiError>>,
    {
        let options = CacheOptions {
            identity_only: true,
            ..options
        };
        self.get_encoded_bytes_with_options(server, event_id, suffix, ttl_secs, fetch, options)
            .await
            .map(|cached| cached.bytes)
    }

    async fn fetch_and_maybe_cache_static_bytes<Fut>(
        &self,
        fetch: Fut,
        key: String,
        ttl_secs: u64,
        options: CacheOptions,
    ) -> Result<CachedJson, ApiError>
    where
        Fut: Future<Output = Result<Bytes, ApiError>>,
    {
        let bytes = fetch.await?;
        let span = locate_fresh_bytes(options, &bytes);
        if bytes.len() > options.max_value_bytes {
            tracing::debug!(
                cache_status = "static_too_large",
                bytes = bytes.len(),
                max = options.max_value_bytes,
                "api static cache value too large"
            );
            return Ok(CachedJson::identity(bytes).with_span(span));
        }
        match self.write_l2_static(&key, bytes.clone(), ttl_secs).await {
            Ok(()) => self.store_l1_located(
                key,
                bytes.clone(),
                L1Life::Static {
                    ttl_secs,
                    remaining_ms: None,
                },
                span,
            ),
            Err(err) => tracing::warn!(%err, "api static cache write failed"),
        }
        Ok(CachedJson::identity(bytes).with_span(span))
    }
}
#[derive(Clone)]
struct CacheWriteContext {
    server: String,
    event_id: i64,
    epoch: i64,
    value_key: String,
    negative_key: String,
    ttl_secs: u64,
}

#[derive(Clone, Copy)]
struct CacheRequest<'a> {
    server: &'a str,
    event_id: i64,
    suffix: &'a str,
    ttl_secs: u64,
    options: CacheOptions,
}

impl CacheWriteContext {
    fn life(&self) -> L1Life {
        L1Life::Epoch {
            ttl_secs: self.ttl_secs,
        }
    }
}

impl CacheRequest<'_> {
    fn value_key(self, epoch: i64) -> String {
        value_key(self.server, self.event_id, epoch, self.suffix)
    }

    fn epoch_life(self) -> L1Life {
        L1Life::Epoch {
            ttl_secs: self.ttl_secs,
        }
    }

    fn flight_key(self, epoch: i64, lookup: bool) -> String {
        let key = match (self.options.identity_only, lookup) {
            (true, true) => lookup_flight_key,
            (true, false) => dirty_flight_key,
            (false, true) => gzip_lookup_flight_key,
            (false, false) => gzip_flight_key,
        };
        key(self.server, self.event_id, epoch, self.suffix)
    }
    fn write_context(self, epoch: i64, value_key: String) -> CacheWriteContext {
        CacheWriteContext {
            server: self.server.to_owned(),
            event_id: self.event_id,
            epoch,
            negative_key: negative_key(self.server, self.event_id, epoch, self.suffix),
            value_key,
            ttl_secs: self.ttl_secs,
        }
    }
}

#[derive(Clone, Copy)]
struct CacheOptions {
    max_value_bytes: usize,
    is_batch: bool,
    identity_only: bool,
    check: CachedCheck,
}

/// What an L2 value must pass before it is served and admitted to L1.
#[derive(Clone, Copy)]
enum CachedCheck {
    None,
    Validate(fn(&Bytes) -> bool),
    /// Validates and locates the consumer's byte range; `None` rejects.
    Locate(fn(&Bytes) -> Option<ByteSpan>),
}

fn cache_status(options: CacheOptions, status: &'static str) -> &'static str {
    if !options.is_batch {
        return status;
    }
    match status {
        "l1_hit" | "l1_gzip_hit" => "batch_l1_hit",
        "l2_hit" | "l2_gzip_hit" => "batch_l2_hit",
        "l2_miss" => "batch_miss",
        "lookup_singleflight_wait" | "singleflight_wait" => "batch_singleflight_wait",
        _ => status,
    }
}

/// `None` when the cached bytes fail the caller's check; otherwise the
/// located span (`Unknown` unless the check is a locator).
fn check_cached_bytes(options: CacheOptions, bytes: &Bytes) -> Option<ByteSpan> {
    match options.check {
        CachedCheck::None => Some(ByteSpan::Unknown),
        CachedCheck::Validate(validate) => validate(bytes).then_some(ByteSpan::Unknown),
        CachedCheck::Locate(locate) => locate(bytes),
    }
}

/// Locates freshly encoded bytes. They came from this process's own
/// encoder, so a locator that rejects them is a bug worth a warning, not a
/// reason to fail the request: the consumer falls back to scanning.
fn locate_fresh_bytes(options: CacheOptions, bytes: &Bytes) -> ByteSpan {
    let CachedCheck::Locate(locate) = options.check else {
        return ByteSpan::Unknown;
    };
    locate(bytes).unwrap_or_else(|| {
        tracing::warn!("api cache locator rejected freshly encoded bytes");
        ByteSpan::Unknown
    })
}

fn validate_json_bytes<T: DeserializeOwned>(bytes: &Bytes) -> bool {
    match sonic_rs::from_slice::<T>(bytes) {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(%err, "api cache cached JSON schema mismatch");
            false
        }
    }
}

fn encode_json_bytes<T: Serialize>(value: &T) -> Result<Bytes, ApiError> {
    sonic_rs::to_vec(value).map(Bytes::from).map_err(|err| {
        tracing::error!(?err, "json encode error");
        ApiError::ServiceUnavailable("json encode error".into())
    })
}
