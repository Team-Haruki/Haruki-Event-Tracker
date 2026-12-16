use crate::api::cache::{ByteSpan, CacheTtl, CachedJson};
use crate::api::error::ApiError;
use crate::api::state::QueryState;
use crate::model::api::TraceRows;
use bytes::Bytes;

/// Return the stored bytes directly to avoid a decode and re-encode on hits.
pub(super) async fn cached<T, Fut>(
    state: &QueryState,
    server: &str,
    event_id: i64,
    suffix: String,
    fetch: Fut,
) -> Result<Bytes, ApiError>
where
    T: serde::Serialize,
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    if let Some(cache) = state.cache() {
        cache
            .get_or_fetch_json_bytes(
                server,
                event_id,
                suffix,
                cache.ttl(CacheTtl::LatestRank),
                fetch,
            )
            .await
    } else {
        encode_fetched(fetch).await
    }
}

/// Trace queries are the heaviest, limiter-guarded reads in the service.
/// Keying them through the per-write epoch would invalidate them on every
/// tracker write — at second-level tracking cadence that means every second,
/// making the trace TTL meaningless and re-running each unique query per
/// request. They use the epoch-free static keyspace with a time bucket in
/// the suffix instead: one computation is reused for up to the trace TTL,
/// and the bucket boundary provides the roll-over. Traces are append-only
/// history, so a result at most one TTL old is semantically fine.
///
/// The boundary is offset per suffix (a deterministic hash, so every
/// process agrees on the key) so the hot traces don't all expire on the
/// same second and rebuild in one burst.
fn trace_bucketed_suffix(suffix: &str, ttl_secs: u64, now_secs: i64) -> String {
    let ttl = i64::try_from(ttl_secs.max(1)).unwrap_or(60);
    let jitter = i64::try_from(fnv1a_64(suffix.as_bytes()) % ttl.unsigned_abs()).unwrap_or(0);
    let bucket = now_secs.saturating_add(jitter) / ttl;
    format!("{suffix}:b{bucket}")
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

pub(super) async fn cached_trace_bytes<T, Fut>(
    state: &QueryState,
    server: &str,
    event_id: i64,
    suffix: String,
    fetch: Fut,
) -> Result<Bytes, ApiError>
where
    T: serde::Serialize,
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    if let Some(cache) = state.cache() {
        let ttl_secs = cache.ttl(CacheTtl::TraceRank);
        let suffix = trace_bucketed_suffix(&suffix, ttl_secs, chrono::Utc::now().timestamp());
        cache
            .get_or_fetch_static_json_bytes(server, event_id, suffix, ttl_secs, fetch)
            .await
    } else {
        encode_fetched(fetch).await
    }
}

async fn encode_fetched<T, Fut>(fetch: Fut) -> Result<Bytes, ApiError>
where
    T: serde::Serialize,
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    fetch.await.and_then(|value| {
        sonic_rs::to_vec(&value).map(Bytes::from).map_err(|err| {
            tracing::error!(?err, "json encode error");
            ApiError::ServiceUnavailable("json encode error".into())
        })
    })
}

/// Overview payloads are the largest responses in the service, so the live
/// (non-replay) path serves the precompressed cache variant: gzip happens
/// once per cache generation instead of once per request, and the response
/// carries its own `Content-Encoding` (the compression layer skips
/// already-encoded bodies).
pub async fn cached_overview_bytes<T, Fut>(
    state: &QueryState,
    server: &str,
    event_id: i64,
    suffix: String,
    replay: bool,
    prefer_gzip: bool,
    fetch: Fut,
) -> Result<CachedJson, ApiError>
where
    T: serde::Serialize,
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    if let Some(cache) = state.cache() {
        if replay {
            cache
                .get_or_fetch_static_json_bytes(
                    server,
                    event_id,
                    suffix,
                    cache.ttl(CacheTtl::ReplayOverview),
                    fetch,
                )
                .await
                .map(CachedJson::identity)
        } else {
            cache
                .get_or_fetch_encoded_json(
                    server,
                    event_id,
                    suffix,
                    cache.ttl(CacheTtl::LatestRank),
                    prefer_gzip,
                    fetch,
                )
                .await
        }
    } else {
        encode_fetched(fetch).await.map(CachedJson::identity)
    }
}

/// A subject trace as the cached JSON bytes of a `SubjectTraceResponseSchema`.
/// Callers decode it (cloud, profile lookups) or splice its `rankData` array
/// into a web detail without decoding the rows ([`cached_trace_rows`]).
/// Cached L2 values are checked for shape (every field but the rows, plus the
/// first row), not by decoding every row; the same check locates the rows'
/// byte range, which travels with the value in L1 so hot details slice
/// instead of rescanning the payload.
pub async fn cached_subject_trace_json<T, Fut>(
    state: &QueryState,
    server: &str,
    event_id: i64,
    suffix: String,
    fetch: Fut,
) -> Result<CachedJson, ApiError>
where
    T: serde::Serialize,
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    if let Some(cache) = state.cache() {
        let ttl_secs = cache.ttl(CacheTtl::TraceRank);
        let suffix = trace_bucketed_suffix(&suffix, ttl_secs, chrono::Utc::now().timestamp());
        cache
            .get_or_fetch_static_json_located(
                server,
                event_id,
                suffix,
                ttl_secs,
                locate_subject_trace_rows,
                fetch,
            )
            .await
    } else {
        encode_fetched(fetch).await.map(CachedJson::identity)
    }
}

/// A subject trace's columns (`TraceColumns`) as cached JSON bytes, keyed
/// and bucketed like the row trace they are derived from; a detail splices
/// them in verbatim (`TracePayload::columns_from_bytes`).
pub async fn cached_trace_columns_json<T, Fut>(
    state: &QueryState,
    server: &str,
    event_id: i64,
    suffix: String,
    fetch: Fut,
) -> Result<Bytes, ApiError>
where
    T: serde::Serialize,
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    if let Some(cache) = state.cache() {
        let ttl_secs = cache.ttl(CacheTtl::TraceRank);
        let suffix = trace_bucketed_suffix(&suffix, ttl_secs, chrono::Utc::now().timestamp());
        cache
            .get_or_fetch_static_json_bytes_checked(
                server,
                event_id,
                suffix,
                ttl_secs,
                Some(trace_columns_json_is_valid),
                fetch,
            )
            .await
    } else {
        encode_fetched(fetch).await
    }
}

fn trace_columns_json_is_valid(json: &Bytes) -> bool {
    match crate::model::trace_columns::TraceColumns::json_is_well_formed(json) {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(%err, "api cache cached trace columns are malformed");
            false
        }
    }
}

/// The `rankData` rows of a cached subject trace, sliced out by the range
/// the cache located; a value without a range is scanned.
pub fn cached_trace_rows(json: &CachedJson) -> sonic_rs::Result<TraceRows> {
    match json.span {
        ByteSpan::Unknown => TraceRows::from_trace_json(&json.bytes),
        ByteSpan::Absent => TraceRows::from_trace_json_range(&json.bytes, None),
        ByteSpan::Range { start, end } => {
            TraceRows::from_trace_json_range(&json.bytes, Some(start..end))
        }
    }
}

fn locate_subject_trace_rows(json: &Bytes) -> Option<ByteSpan> {
    match crate::model::api::SubjectTraceResponseSchema::rank_data_range(json) {
        Ok(Some(range)) => Some(ByteSpan::Range {
            start: range.start,
            end: range.end,
        }),
        Ok(None) => Some(ByteSpan::Absent),
        Err(err) => {
            tracing::warn!(%err, "api cache cached subject trace is malformed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trace_bucket_rolls_over_at_ttl_boundaries_offset_per_suffix() {
        let jitter = |suffix: &str, ttl: u64| (fnv1a_64(suffix.as_bytes()) % ttl) as i64;
        let boundary = 60 - jitter("t", 60);
        assert!((1..=60).contains(&boundary));
        assert_eq!(
            trace_bucketed_suffix("t", 60, 0),
            format!("t:b{}", jitter("t", 60) / 60)
        );
        assert_eq!(
            trace_bucketed_suffix("t", 60, boundary - 1),
            trace_bucketed_suffix("t", 60, 0)
        );
        assert_ne!(
            trace_bucketed_suffix("t", 60, boundary),
            trace_bucketed_suffix("t", 60, boundary - 1)
        );
        assert_eq!(
            trace_bucketed_suffix("t", 60, boundary + 59),
            format!("t:b{}", 1 + jitter("t", 60) / 60)
        );
        // Every bucket spans exactly one TTL.
        let mut changes = 0;
        for now in 1..=600 {
            if trace_bucketed_suffix("x", 60, now) != trace_bucketed_suffix("x", 60, now - 1) {
                changes += 1;
            }
        }
        assert_eq!(changes, 10);
        // The offset is a pure function of the suffix and spreads suffixes
        // across the window.
        let offsets: std::collections::HashSet<i64> = (0..64)
            .map(|i| jitter(&format!("web:v2:total:subject:user:{i}:limit=None"), 60))
            .collect();
        assert!(offsets.len() > 16, "{offsets:?}");
        assert_eq!(fnv1a_64(b"abc"), 0xe71f_a219_0541_574b);
        // A zero TTL must not divide by zero.
        assert_eq!(trace_bucketed_suffix("t", 0, 5), "t:b5");
    }
}
