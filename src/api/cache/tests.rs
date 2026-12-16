use super::*;
use super::{
    dynamic::{etag_for, gzip_bytes},
    keys::control_cache_key,
    l2::L2EncodedRead,
};
use crate::api::http_cache::strong_etag;
use crate::cache_epoch::dirty_key;
use serde::Deserialize;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;

static NEXT_EVENT_ID: AtomicI64 = AtomicI64::new(900_000);

async fn coverage_redis() -> Option<ConnectionManager> {
    let Ok(url) = std::env::var("HARUKI_COVERAGE_REDIS_URL") else {
        return None;
    };
    let client = redis::Client::open(url).expect("coverage Redis URL should be valid");
    Some(
        ConnectionManager::new(client)
            .await
            .expect("coverage Redis should be reachable"),
    )
}

fn next_event_id() -> i64 {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    millis * 1_000 + NEXT_EVENT_ID.fetch_add(1, Ordering::Relaxed) % 1_000
}

fn test_config() -> ApiCacheConfig {
    ApiCacheConfig {
        enabled: true,
        local_control_ttl_ms: 60_000,
        local_value_ttl_ms: 60_000,
        precompress_min_bytes: 1,
        max_value_bytes: 1024 * 1024,
        batch_max_value_bytes: 4 * 1024 * 1024,
        ..ApiCacheConfig::default()
    }
}

fn test_cache(conn: &ConnectionManager, cfg: &ApiCacheConfig) -> ApiCache {
    ApiCache::new(vec![conn.clone()], cfg.clone())
}

#[tokio::test]
async fn ttl_selection_and_zero_ttl_bypass_cover_public_entrypoints() {
    let Some(conn) = coverage_redis().await else {
        return;
    };
    let mut cfg = test_config();
    cfg.default_ttl_secs = 9;
    cfg.latest_rank_ttl_secs = 0;
    cfg.trace_rank_ttl_secs = 2;
    cfg.batch_trace_rank_ttl_secs = 3;
    cfg.user_data_ttl_secs = 4;
    cfg.replay_overview_ttl_secs = 5;
    let cache = test_cache(&conn, &cfg);
    assert_eq!(cache.ttl(CacheTtl::LatestRank), 9);
    assert_eq!(cache.ttl(CacheTtl::TraceRank), 2);
    assert_eq!(cache.ttl(CacheTtl::BatchTraceRank), 3);
    assert_eq!(cache.ttl(CacheTtl::UserData), 4);
    assert_eq!(cache.ttl(CacheTtl::ReplayOverview), 5);

    assert_eq!(
        cache
            .get_or_fetch("jp", 1, "typed".into(), 0, async { Ok(7_i64) })
            .await
            .unwrap(),
        7
    );
    assert_eq!(
        cache
            .get_or_fetch_static("jp", 1, "static".into(), 0, async { Ok(8_i64) })
            .await
            .unwrap(),
        8
    );
    assert_eq!(
        cache
            .get_or_fetch_json_bytes("jp", 1, "json".into(), 0, async { Ok(9_i64) })
            .await
            .unwrap(),
        Bytes::from_static(b"9")
    );
    assert_eq!(
        cache
            .get_or_fetch_static_json_bytes("jp", 1, "static-json".into(), 0, async { Ok(10_i64) })
            .await
            .unwrap(),
        Bytes::from_static(b"10")
    );
    let encoded = cache
        .get_or_fetch_encoded_json("jp", 1, "encoded".into(), 0, false, async { Ok(11_i64) })
        .await
        .unwrap();
    assert_eq!(encoded.encoding, CachedJsonEncoding::Identity);
    let batch = cache
        .get_or_fetch_batch_encoded_json("jp", 1, "batch".into(), 0, false, async {
            Ok(Bytes::from_static(b"batch"))
        })
        .await
        .unwrap();
    assert_eq!(batch.bytes, Bytes::from_static(b"batch"));
}

#[tokio::test]
async fn l2_resolvers_cover_hit_miss_negative_invalid_and_error_paths() {
    let Some(conn) = coverage_redis().await else {
        return;
    };
    let cache = test_cache(&conn, &test_config());
    let event_id = next_event_id();
    let options = CacheOptions {
        max_value_bytes: 1024,
        is_batch: false,
        identity_only: false,
        check: CachedCheck::None,
    };
    let request = CacheRequest {
        server: "jp",
        event_id,
        suffix: "resolver",
        ttl_secs: 60,
        options,
    };
    let key = request.value_key(0);
    let encoded_request = request;
    let request = CacheRequest {
        options: CacheOptions {
            identity_only: true,
            ..options
        },
        ..request
    };
    let bytes = cache
        .resolve_l2_encoded(
            request,
            0,
            key.clone(),
            Ok(L2EncodedRead::Identity(Bytes::from_static(b"hit"))),
            async { Ok(Bytes::from_static(b"unused")) },
        )
        .await
        .unwrap();
    assert_eq!(bytes.bytes, Bytes::from_static(b"hit"));

    let invalid_request = CacheRequest {
        options: CacheOptions {
            check: CachedCheck::Validate(|_| false),
            identity_only: true,
            ..options
        },
        ..request
    };
    let bytes = cache
        .resolve_l2_encoded(
            invalid_request,
            0,
            key.clone(),
            Ok(L2EncodedRead::Identity(Bytes::from_static(b"invalid"))),
            async { Ok(Bytes::from_static(b"refetched")) },
        )
        .await
        .unwrap();
    assert_eq!(bytes.bytes, Bytes::from_static(b"refetched"));
    assert!(matches!(
        cache
            .resolve_l2_encoded(
                request,
                0,
                key.clone(),
                Ok(L2EncodedRead::NotFound),
                async { Ok(Bytes::new()) },
            )
            .await,
        Err(ApiError::NotFound)
    ));
    assert_eq!(
        cache
            .resolve_l2_encoded(request, 0, key.clone(), Ok(L2EncodedRead::Miss), async {
                Ok(Bytes::from_static(b"miss"))
            },)
            .await
            .unwrap()
            .bytes,
        Bytes::from_static(b"miss")
    );
    let redis_error = || redis::RedisError::from((redis::ErrorKind::Io, "test error"));
    assert_eq!(
        cache
            .resolve_l2_encoded(request, 0, key.clone(), Err(redis_error()), async {
                Ok(Bytes::from_static(b"fallback"))
            },)
            .await
            .unwrap()
            .bytes,
        Bytes::from_static(b"fallback")
    );

    let request = encoded_request;
    let encoded = cache
        .resolve_l2_encoded(
            request,
            0,
            key.clone(),
            Ok(L2EncodedRead::Gzip(Bytes::from_static(b"gzip"))),
            async { Ok(Bytes::new()) },
        )
        .await
        .unwrap();
    assert_eq!(encoded.encoding, CachedJsonEncoding::Gzip);
    let encoded = cache
        .resolve_l2_encoded(
            request,
            0,
            key.clone(),
            Ok(L2EncodedRead::Identity(Bytes::from_static(b"identity"))),
            async { Ok(Bytes::new()) },
        )
        .await
        .unwrap();
    assert_eq!(encoded.encoding, CachedJsonEncoding::Gzip);
    assert!(matches!(
        cache
            .resolve_l2_encoded(
                request,
                0,
                key.clone(),
                Ok(L2EncodedRead::NotFound),
                async { Ok(Bytes::new()) },
            )
            .await,
        Err(ApiError::NotFound)
    ));
    let encoded = cache
        .resolve_l2_encoded(request, 0, key.clone(), Ok(L2EncodedRead::Miss), async {
            Ok(Bytes::from_static(b"miss"))
        })
        .await
        .unwrap();
    assert_eq!(encoded.encoding, CachedJsonEncoding::Gzip);
    let encoded = cache
        .resolve_l2_encoded(request, 0, key, Err(redis_error()), async {
            Ok(Bytes::from_static(b"fallback"))
        })
        .await
        .unwrap();
    assert_eq!(encoded.encoding, CachedJsonEncoding::Gzip);
}

async fn redis_set(conn: &mut ConnectionManager, key: &str, value: &[u8]) {
    redis::cmd("SET")
        .arg(key)
        .arg(value)
        .query_async::<()>(conn)
        .await
        .unwrap();
}

#[test]
fn builds_epoch_value_keys() {
    assert_eq!(
        value_key("JP", 137, 3, "trace:rank:100"),
        "haruki:tracker:jp:137:api_cache:v3:trace:rank:100"
    );
    assert_eq!(
        negative_key("JP", 137, 3, "trace:rank:100"),
        "haruki:tracker:jp:137:api_cache:v3:trace:rank:100:not_found"
    );
    assert_eq!(
        dirty_flight_key("JP", 137, 3, "trace:rank:100"),
        "haruki:tracker:jp:137:api_cache:dirty:v3:trace:rank:100"
    );
    assert_eq!(
        lookup_flight_key("JP", 137, 3, "trace:rank:100"),
        "haruki:tracker:jp:137:api_cache:lookup:v3:trace:rank:100"
    );
    assert_eq!(
        control_cache_key("JP", 137),
        "haruki:tracker:jp:137:api_cache:control"
    );
    assert_eq!(
        dirty_key("en", 200),
        "haruki:tracker:en:200:api_cache:dirty"
    );
}

#[test]
fn etags_are_digested_for_web_values_only() {
    let bytes = Bytes::from_static(b"gzip-bytes");
    let web = CacheOptions {
        max_value_bytes: 1024,
        is_batch: false,
        identity_only: false,
        check: CachedCheck::None,
    };
    assert_eq!(etag_for(web, &bytes), Some(strong_etag(&bytes)));
    let batch = CacheOptions {
        is_batch: true,
        ..web
    };
    assert_eq!(etag_for(batch, &bytes), None);
}

#[test]
fn cached_checks_validate_and_locate() {
    let none = CacheOptions {
        max_value_bytes: 1024,
        is_batch: false,
        identity_only: false,
        check: CachedCheck::None,
    };
    let bytes = Bytes::from_static(b"{\"rows\":[1]}");
    assert_eq!(check_cached_bytes(none, &bytes), Some(ByteSpan::Unknown));
    assert_eq!(locate_fresh_bytes(none, &bytes), ByteSpan::Unknown);

    let validate = CacheOptions {
        check: CachedCheck::Validate(|bytes| bytes.starts_with(b"{")),
        ..none
    };
    assert_eq!(
        check_cached_bytes(validate, &bytes),
        Some(ByteSpan::Unknown)
    );
    assert_eq!(
        check_cached_bytes(validate, &Bytes::from_static(b"nope")),
        None
    );

    fn locate(bytes: &Bytes) -> Option<ByteSpan> {
        let start = bytes.iter().position(|b| *b == b'[')?;
        let end = bytes.iter().rposition(|b| *b == b']')? + 1;
        Some(ByteSpan::Range { start, end })
    }
    let located = CacheOptions {
        check: CachedCheck::Locate(locate),
        ..none
    };
    let span = ByteSpan::Range { start: 8, end: 11 };
    assert_eq!(check_cached_bytes(located, &bytes), Some(span));
    assert_eq!(locate_fresh_bytes(located, &bytes), span);
    let flat = Bytes::from_static(b"{}");
    assert_eq!(check_cached_bytes(located, &flat), None);
    assert_eq!(locate_fresh_bytes(located, &flat), ByteSpan::Unknown);
}

#[derive(Deserialize, Serialize, PartialEq, Debug, Clone)]
struct TypedCachePayload {
    #[serde(default)]
    items: Vec<i64>,
}

#[test]
fn typed_cache_validation_allows_default_empty_collections() {
    assert!(validate_json_bytes::<TypedCachePayload>(
        &Bytes::from_static(br#"{}"#)
    ));
    assert!(validate_json_bytes::<TypedCachePayload>(
        &Bytes::from_static(br#"{"items":[2]}"#)
    ));
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
struct StrictTypedCachePayload {
    items: Vec<i64>,
}

#[test]
fn typed_cache_validation_rejects_schema_mismatch() {
    assert!(!validate_json_bytes::<StrictTypedCachePayload>(
        &Bytes::from_static(br#"{"oldItems":[1]}"#)
    ));
}

#[test]
fn gzip_bytes_roundtrips_json() {
    let source = Bytes::from_static(br#"{"ok":true,"items":[1,2,3]}"#);
    let encoded = gzip_bytes(&source, 1).unwrap();
    assert!(encoded.len() > 10);

    let mut decoder = flate2::read::GzDecoder::new(encoded.as_ref());
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decoded).unwrap();
    assert_eq!(decoded, source.as_ref());
}

#[tokio::test]
async fn redis_cache_covers_dynamic_l1_l2_dirty_and_negative_paths() {
    let Some(mut conn) = coverage_redis().await else {
        return;
    };
    let event_id = next_event_id();
    let cfg = test_config();
    let cache = test_cache(&conn, &cfg);

    let first = cache
        .get_or_fetch::<TypedCachePayload, _>("JP", event_id, "typed".into(), 60, async {
            Ok(TypedCachePayload { items: vec![1] })
        })
        .await
        .unwrap();
    assert_eq!(first.items, vec![1]);

    let l1 = cache
        .get_or_fetch::<TypedCachePayload, _>("jp", event_id, "typed".into(), 60, async {
            Err(ApiError::ServiceUnavailable("should not fetch".into()))
        })
        .await
        .unwrap();
    assert_eq!(l1.items, vec![1]);

    let l2_cache = test_cache(&conn, &cfg);
    let l2 = l2_cache
        .get_or_fetch_json_bytes::<TypedCachePayload, _>(
            "jp",
            event_id,
            "typed".into(),
            60,
            async { Err(ApiError::ServiceUnavailable("should not fetch".into())) },
        )
        .await
        .unwrap();
    assert_eq!(
        sonic_rs::from_slice::<TypedCachePayload>(&l2)
            .unwrap()
            .items,
        vec![1]
    );

    let control_miss = l2_cache
        .get_or_fetch_json_bytes::<TypedCachePayload, _>(
            "jp",
            event_id,
            "other".into(),
            60,
            async { Ok(TypedCachePayload { items: vec![2] }) },
        )
        .await
        .unwrap();
    assert_eq!(
        sonic_rs::from_slice::<TypedCachePayload>(&control_miss)
            .unwrap()
            .items,
        vec![2]
    );

    begin_event_update(&mut conn, "JP", event_id).await.unwrap();
    let l1_dirty_cache = test_cache(&conn, &cfg);
    l1_dirty_cache.store_l1_control(control_cache_key("jp", event_id), 0, true);
    let l1_dirty = l1_dirty_cache
        .get_or_fetch_json_bytes::<TypedCachePayload, _>(
            "jp",
            event_id,
            "dirty-l1".into(),
            60,
            async { Ok(TypedCachePayload { items: vec![30] }) },
        )
        .await
        .unwrap();
    assert_eq!(
        sonic_rs::from_slice::<TypedCachePayload>(&l1_dirty)
            .unwrap()
            .items,
        vec![30]
    );

    let dirty_cache = test_cache(&conn, &cfg);
    let dirty = dirty_cache
        .get_or_fetch_json_bytes::<TypedCachePayload, _>(
            "jp",
            event_id,
            "dirty".into(),
            60,
            async { Ok(TypedCachePayload { items: vec![3] }) },
        )
        .await
        .unwrap();
    assert_eq!(
        sonic_rs::from_slice::<TypedCachePayload>(&dirty)
            .unwrap()
            .items,
        vec![3]
    );
    abort_event_update(&mut conn, "jp", event_id).await.unwrap();

    let negative_cache = test_cache(&conn, &cfg);
    assert!(matches!(
        negative_cache
            .get_or_fetch_json_bytes::<TypedCachePayload, _>(
                "jp",
                event_id,
                "missing".into(),
                60,
                async { Err(ApiError::NotFound) },
            )
            .await,
        Err(ApiError::NotFound)
    ));
    let negative_l2 = test_cache(&conn, &cfg);
    assert!(matches!(
        negative_l2
            .get_or_fetch_json_bytes::<TypedCachePayload, _>(
                "jp",
                event_id,
                "missing".into(),
                60,
                async { Ok(TypedCachePayload { items: vec![99] }) },
            )
            .await,
        Err(ApiError::NotFound)
    ));

    finish_event_update(&mut conn, "jp", event_id)
        .await
        .unwrap();
    let epoch_cache = test_cache(&conn, &cfg);
    let refreshed = epoch_cache
        .get_or_fetch_json_bytes::<TypedCachePayload, _>(
            "jp",
            event_id,
            "typed".into(),
            60,
            async { Ok(TypedCachePayload { items: vec![4] }) },
        )
        .await
        .unwrap();
    assert_eq!(
        sonic_rs::from_slice::<TypedCachePayload>(&refreshed)
            .unwrap()
            .items,
        vec![4]
    );
}

#[tokio::test]
async fn redis_cache_refetches_invalid_dynamic_and_static_json() {
    let Some(mut conn) = coverage_redis().await else {
        return;
    };
    let event_id = next_event_id();
    let cfg = test_config();
    let dynamic_key = value_key("jp", event_id, 0, "invalid");
    redis_set(&mut conn, &dynamic_key, br#"{"oldItems":[1]}"#).await;

    let cache = test_cache(&conn, &cfg);
    let dynamic = cache
        .get_or_fetch::<StrictTypedCachePayload, _>("jp", event_id, "invalid".into(), 60, async {
            Ok(StrictTypedCachePayload { items: vec![5] })
        })
        .await
        .unwrap();
    assert_eq!(dynamic.items, vec![5]);

    let controlled_key = value_key("jp", event_id, 0, "controlled-invalid");
    redis_set(&mut conn, &controlled_key, br#"{"oldItems":[2]}"#).await;
    let controlled = test_cache(&conn, &cfg);
    controlled.store_l1_control(control_cache_key("jp", event_id), 0, false);
    let result = controlled
        .get_or_fetch::<StrictTypedCachePayload, _>(
            "jp",
            event_id,
            "controlled-invalid".into(),
            60,
            async { Ok(StrictTypedCachePayload { items: vec![6] }) },
        )
        .await
        .unwrap();
    assert_eq!(result.items, vec![6]);

    let static_key = static_value_key("jp", event_id, "static-invalid");
    redis_set(&mut conn, &static_key, br#"{"oldItems":[3]}"#).await;
    let static_cache = test_cache(&conn, &cfg);
    let result = static_cache
        .get_or_fetch_static::<StrictTypedCachePayload, _>(
            "jp",
            event_id,
            "static-invalid".into(),
            60,
            async { Ok(StrictTypedCachePayload { items: vec![7] }) },
        )
        .await
        .unwrap();
    assert_eq!(result.items, vec![7]);

    let static_l2 = test_cache(&conn, &cfg)
        .get_or_fetch_static_json_bytes::<StrictTypedCachePayload, _>(
            "jp",
            event_id,
            "static-invalid".into(),
            60,
            async { Err(ApiError::ServiceUnavailable("should not fetch".into())) },
        )
        .await
        .unwrap();
    assert_eq!(
        sonic_rs::from_slice::<StrictTypedCachePayload>(&static_l2)
            .unwrap()
            .items,
        vec![7]
    );
}

#[tokio::test]
async fn redis_cache_locates_static_values_on_every_tier() {
    let Some(mut conn) = coverage_redis().await else {
        return;
    };
    fn locate(bytes: &Bytes) -> Option<ByteSpan> {
        let start = bytes.iter().position(|b| *b == b'[')?;
        let end = bytes.iter().rposition(|b| *b == b']')? + 1;
        Some(ByteSpan::Range { start, end })
    }
    let event_id = next_event_id();
    let cfg = test_config();
    let cache = test_cache(&conn, &cfg);
    let payload = TypedCachePayload { items: vec![4, 5] };
    let expected = ByteSpan::Range { start: 9, end: 14 };

    // Fresh encode: located once, kept in L1.
    let fresh = cache
        .get_or_fetch_static_json_located("jp", event_id, "located".into(), 60, locate, async {
            Ok(payload.clone())
        })
        .await
        .unwrap();
    assert_eq!(fresh.bytes, Bytes::from_static(br#"{"items":[4,5]}"#));
    assert_eq!(fresh.span, expected);
    let l1 = cache
        .get_or_fetch_static_json_located::<TypedCachePayload, _>(
            "jp",
            event_id,
            "located".into(),
            60,
            locate,
            async { Err(ApiError::ServiceUnavailable("should not fetch".into())) },
        )
        .await
        .unwrap();
    assert_eq!(l1.span, expected);

    // L2 hit in another process: the locator runs on the way into L1.
    let other = test_cache(&conn, &cfg);
    let l2 = other
        .get_or_fetch_static_json_located::<TypedCachePayload, _>(
            "jp",
            event_id,
            "located".into(),
            60,
            locate,
            async { Err(ApiError::ServiceUnavailable("should not fetch".into())) },
        )
        .await
        .unwrap();
    assert_eq!(l2.span, expected);
    assert_eq!(l2.bytes, fresh.bytes);

    // An L2 value the locator rejects is a miss.
    let key = static_value_key("jp", event_id, "located-bad");
    redis_set(&mut conn, &key, b"{}").await;
    let refetched = test_cache(&conn, &cfg)
        .get_or_fetch_static_json_located("jp", event_id, "located-bad".into(), 60, locate, async {
            Ok(TypedCachePayload { items: vec![6] })
        })
        .await
        .unwrap();
    assert_eq!(refetched.span, ByteSpan::Range { start: 9, end: 12 });

    // TTL 0 bypasses the cache but still locates.
    let bypass = cache
        .get_or_fetch_static_json_located("jp", event_id, "located-0".into(), 0, locate, async {
            Ok(TypedCachePayload { items: vec![7] })
        })
        .await
        .unwrap();
    assert_eq!(bypass.span, ByteSpan::Range { start: 9, end: 12 });
}

#[tokio::test]
async fn redis_cache_covers_gzip_l1_l2_and_batch_paths() {
    let Some(mut conn) = coverage_redis().await else {
        return;
    };
    let event_id = next_event_id();
    let cfg = test_config();
    let cache = test_cache(&conn, &cfg);

    let encoded = cache
        .get_or_fetch_encoded_json::<TypedCachePayload, _>(
            "jp",
            event_id,
            "gzip".into(),
            60,
            true,
            async {
                Ok(TypedCachePayload {
                    items: (0..128).collect(),
                })
            },
        )
        .await
        .unwrap();
    assert_eq!(encoded.encoding, CachedJsonEncoding::Gzip);
    // The ETag is the digest of the wire (gzip) bytes, on every tier.
    let etag = strong_etag(&encoded.bytes);
    assert_eq!(encoded.etag, Some(etag.clone()));

    let l1_gzip = cache
        .get_or_fetch_encoded_json::<TypedCachePayload, _>(
            "jp",
            event_id,
            "gzip".into(),
            60,
            true,
            async { Err(ApiError::ServiceUnavailable("should not fetch".into())) },
        )
        .await
        .unwrap();
    assert_eq!(l1_gzip.encoding, CachedJsonEncoding::Gzip);
    assert_eq!(l1_gzip.etag, Some(etag.clone()));

    let combined_l2 = test_cache(&conn, &cfg)
        .get_or_fetch_encoded_json::<TypedCachePayload, _>(
            "jp",
            event_id,
            "gzip".into(),
            60,
            true,
            async { Err(ApiError::ServiceUnavailable("should not fetch".into())) },
        )
        .await
        .unwrap();
    assert_eq!(combined_l2.encoding, CachedJsonEncoding::Gzip);
    assert_eq!(combined_l2.etag, Some(etag.clone()));

    let l2_cache = test_cache(&conn, &cfg);
    l2_cache.store_l1_control(control_cache_key("jp", event_id), 0, false);
    let l2_gzip = l2_cache
        .get_or_fetch_encoded_json::<TypedCachePayload, _>(
            "jp",
            event_id,
            "gzip".into(),
            60,
            true,
            async { Err(ApiError::ServiceUnavailable("should not fetch".into())) },
        )
        .await
        .unwrap();
    assert_eq!(l2_gzip.encoding, CachedJsonEncoding::Gzip);
    assert_eq!(l2_gzip.etag, Some(etag));

    let value = value_key("jp", event_id, 0, "identity-only");
    redis_set(&mut conn, &value, br#"{"items":[8,9]}"#).await;
    let identity_cache = test_cache(&conn, &cfg);
    identity_cache.store_l1_control(control_cache_key("jp", event_id), 0, false);
    let rebuilt = identity_cache
        .get_or_fetch_encoded_json::<TypedCachePayload, _>(
            "jp",
            event_id,
            "identity-only".into(),
            60,
            true,
            async { Err(ApiError::ServiceUnavailable("should not fetch".into())) },
        )
        .await
        .unwrap();
    assert_eq!(rebuilt.encoding, CachedJsonEncoding::Gzip);

    let batch = cache
        .get_or_fetch_batch_encoded_json("jp", event_id, "batch".into(), 60, true, async {
            Ok(Bytes::from_static(br#"{"items":[10]}"#))
        })
        .await
        .unwrap();
    assert_eq!(batch.encoding, CachedJsonEncoding::Gzip);
    assert!(batch.etag.is_none());

    let identity = cache
        .get_or_fetch_batch_encoded_json(
            "jp",
            event_id,
            "batch-identity".into(),
            60,
            false,
            async { Ok(Bytes::from_static(br#"{"items":[11]}"#)) },
        )
        .await
        .unwrap();
    assert_eq!(identity.encoding, CachedJsonEncoding::Identity);

    begin_event_update(&mut conn, "jp", event_id).await.unwrap();
    let dirty_cache = test_cache(&conn, &cfg);
    dirty_cache.store_l1_control(control_cache_key("jp", event_id), 0, true);
    let dirty = dirty_cache
        .get_or_fetch_encoded_json::<TypedCachePayload, _>(
            "jp",
            event_id,
            "dirty-gzip".into(),
            60,
            true,
            async { Ok(TypedCachePayload { items: vec![14] }) },
        )
        .await
        .unwrap();
    assert_eq!(dirty.encoding, CachedJsonEncoding::Gzip);
    abort_event_update(&mut conn, "jp", event_id).await.unwrap();
}

#[tokio::test]
async fn redis_cache_covers_encoded_negative_miss_and_identity_fallbacks() {
    let Some(conn) = coverage_redis().await else {
        return;
    };
    let event_id = next_event_id();
    let mut cfg = test_config();
    let cache = test_cache(&conn, &cfg);

    assert!(matches!(
        cache
            .get_or_fetch_encoded_json::<TypedCachePayload, _>(
                "jp",
                event_id,
                "encoded-missing".into(),
                60,
                true,
                async { Err(ApiError::NotFound) },
            )
            .await,
        Err(ApiError::NotFound)
    ));
    let negative = test_cache(&conn, &cfg);
    negative.store_l1_control(control_cache_key("jp", event_id), 0, false);
    assert!(matches!(
        negative
            .get_or_fetch_encoded_json::<TypedCachePayload, _>(
                "jp",
                event_id,
                "encoded-missing".into(),
                60,
                true,
                async { Ok(TypedCachePayload { items: vec![1] }) },
            )
            .await,
        Err(ApiError::NotFound)
    ));

    cfg.precompress_gzip_enabled = false;
    let identity_cache = test_cache(&conn, &cfg);
    let identity = identity_cache
        .get_or_fetch_encoded_json("jp", event_id, "disabled-gzip".into(), 60, true, async {
            Ok(TypedCachePayload { items: vec![12] })
        })
        .await
        .unwrap();
    assert_eq!(identity.encoding, CachedJsonEncoding::Identity);

    let bypass = identity_cache
        .get_or_fetch_static_json_bytes("jp", event_id, "ttl-zero".into(), 0, async {
            Ok(TypedCachePayload { items: vec![13] })
        })
        .await
        .unwrap();
    assert_eq!(
        sonic_rs::from_slice::<TypedCachePayload>(&bypass)
            .unwrap()
            .items,
        vec![13]
    );
}

#[tokio::test]
async fn cache_handles_oversized_and_large_gzip_payloads() {
    let Some(conn) = coverage_redis().await else {
        return;
    };
    let event_id = next_event_id();
    let mut cfg = test_config();
    cfg.max_value_bytes = 1;
    cfg.batch_max_value_bytes = 1;
    let cache = test_cache(&conn, &cfg);

    let oversized = cache
        .get_or_fetch_json_bytes("jp", event_id, "oversized".into(), 60, async {
            Ok(TypedCachePayload { items: vec![1, 2] })
        })
        .await
        .unwrap();
    assert!(!oversized.is_empty());

    let batch = cache
        .get_or_fetch_batch_encoded_json(
            "jp",
            event_id,
            "oversized-batch".into(),
            60,
            true,
            async { Ok(Bytes::from(vec![b'x'; 64])) },
        )
        .await
        .unwrap();
    assert_eq!(batch.encoding, CachedJsonEncoding::Gzip);

    let large = cache
        .get_or_fetch_encoded_json("jp", event_id, "large-gzip".into(), 0, true, async {
            Ok(TypedCachePayload {
                items: (0..20_000).collect(),
            })
        })
        .await
        .unwrap();
    assert_eq!(large.encoding, CachedJsonEncoding::Gzip);
    assert!(large.bytes.len() > 100);
}

#[tokio::test]
async fn epoch_change_during_fetch_rejects_both_representations() {
    let Some(mut conn) = coverage_redis().await else {
        return;
    };
    for gzip in [false, true] {
        let event = next_event_id();
        let cache = test_cache(&conn, &test_config());
        let fetch = async {
            finish_event_update(&mut conn, "jp", event).await.unwrap();
            Ok(vec![42])
        };
        if gzip {
            let body = cache
                .get_or_fetch_encoded_json("jp", event, "test".into(), 60, true, fetch)
                .await
                .unwrap();
            assert_eq!(body.epoch, None);
            assert_eq!(body.encoding, CachedJsonEncoding::Gzip);
        } else {
            let (value, epoch) = cache
                .get_or_fetch_versioned("jp", event, "test".into(), 60, fetch)
                .await
                .unwrap();
            assert_eq!(value, [42]);
            assert_eq!(epoch, None);
        }
        let key = value_key("jp", event, 0, "test");
        for key in [&key, &keys::gzip_key(&key)] {
            assert!(cache.l1.get_value(key).is_none());
            assert!(matches!(
                cache.read_l2_value(key).await.unwrap(),
                L2ValueRead::Miss
            ));
        }
    }
}

#[tokio::test]
async fn identity_and_gzip_share_bytes_without_mixing_wire_formats() {
    let Some(conn) = coverage_redis().await else {
        return;
    };
    let event = next_event_id();
    let cache = test_cache(&conn, &test_config());
    let (_, epoch) = cache
        .get_or_fetch_versioned("jp", event, "test".into(), 60, async { Ok(vec![1, 2]) })
        .await
        .unwrap();
    assert_eq!(epoch, Some(0));
    let gzip = cache
        .get_or_fetch_encoded_json("jp", event, "test".into(), 60, true, async { Ok(vec![3]) })
        .await
        .unwrap();
    assert_eq!(gzip.encoding, CachedJsonEncoding::Gzip);
    assert_eq!(gzip.epoch, epoch);
    let mut decoder = flate2::read::GzDecoder::new(gzip.bytes.as_ref());
    let mut body = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut body).unwrap();
    assert_eq!(body, b"[1,2]");
    let plain = cache
        .get_or_fetch_encoded_json("jp", event, "test".into(), 60, false, async { Ok(vec![4]) })
        .await
        .unwrap();
    assert_eq!(plain.encoding, CachedJsonEncoding::Identity);
    assert_eq!(plain.bytes, body);
}
