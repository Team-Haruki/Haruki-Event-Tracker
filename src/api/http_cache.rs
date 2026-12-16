//! HTTP caching headers for the public web group (`/api/v2/web/...`).
//!
//! Every `200` gets a strong `ETag` (a digest of the exact bytes on the
//! wire, so identity / gzip / br representations never share a tag) and
//! `If-None-Match` answers `304`. `Cache-Control` depends on what the
//! response is:
//!
//! - `private, no-store` for anything tied to a person: the `/private/`
//!   routes and raw-UID lookups (handlers mark those with [`private`]).
//! - `public, max-age=86400, immutable` when the request carries
//!   `v=<epoch>` and the bytes are the ones the API cache holds for exactly
//!   that epoch ([`ServedEpoch`]). A version's data never changes, so the
//!   URL can be cached anywhere.
//! - `public, max-age=1, stale-while-revalidate=5` for everything else,
//!   including a `v` that doesn't match what was served.
//!
//! `v` is never part of the server-side cache key: handlers ignore it and
//! the key already contains the epoch.
//!
//! The layer sits outside `CompressionLayer`, so it hashes (and counts
//! `Content-Length` of) what is actually sent. Bodies served from the
//! precompressed cache carry their digest along ([`PrecomputedEtag`], made
//! once per cache generation) and skip the per-request hash, as long as the
//! response still has the encoding the digest was made for. WebSocket
//! request frames run the web routes without this layer and are unaffected.

use axum::body::{Body, HttpBody, to_bytes};
use axum::extract::Request;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, ETAG, IF_NONE_MATCH, VARY,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

pub const LIVE_CACHE_CONTROL: &str = "public, max-age=1, stale-while-revalidate=5";
pub const VERSIONED_CACHE_CONTROL: &str = "public, max-age=86400, immutable";
pub const PRIVATE_CACHE_CONTROL: &str = "private, no-store";
const UNCACHEABLE_CACHE_CONTROL: &str = "no-store";
const WEB_PREFIX: &str = "/api/v2/web/";
/// Web responses are at most a few MB; this only bounds a runaway body.
const MAX_BUFFERED_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Response extension: the API-cache epoch the body's bytes belong to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServedEpoch(pub i64);

/// Response extension: never let a shared cache keep this response.
#[derive(Clone, Copy, Debug)]
pub struct PrivateResponse;

/// Response extension: the strong ETag of the body's exact bytes, digested
/// when they were produced, and the `Content-Encoding` they carried then.
/// It is honoured only while the response still has that encoding; a body
/// the compression layer re-encoded is hashed like any other.
#[derive(Clone, Debug)]
pub struct PrecomputedEtag {
    pub etag: HeaderValue,
    pub content_encoding: Option<HeaderValue>,
}

pub fn private(response: impl IntoResponse) -> Response {
    let mut response = response.into_response();
    response.extensions_mut().insert(PrivateResponse);
    response
}

pub async fn web_cache_headers(req: Request, next: Next) -> Response {
    let head = req.method() == Method::HEAD;
    if (!head && req.method() != Method::GET) || !req.uri().path().starts_with(WEB_PREFIX) {
        return next.run(req).await;
    }
    let requested_version = requested_version(req.uri().query());
    let if_none_match = req.headers().get(IF_NONE_MATCH).cloned();
    let private_route = req.uri().path().contains("/private/");

    let response = next.run(req).await;
    if private_route || response.extensions().get::<PrivateResponse>().is_some() {
        return with_cache_control(response, PRIVATE_CACHE_CONTROL);
    }
    if response.status() != StatusCode::OK {
        return with_cache_control(response, UNCACHEABLE_CACHE_CONTROL);
    }

    let immutable = requested_version.is_some()
        && response.extensions().get::<ServedEpoch>().map(|e| e.0) == requested_version;
    let cache_control = if immutable {
        VERSIONED_CACHE_CONTROL
    } else {
        LIVE_CACHE_CONTROL
    };
    // The HEAD body is dropped after this layer; skip buffering and
    // hashing it for an ETag.
    if head {
        let mut response = with_cache_control(response, cache_control);
        ensure_vary_accept_encoding(response.headers_mut());
        return response;
    }

    let precomputed = response
        .extensions()
        .get::<PrecomputedEtag>()
        .filter(|tag| response.headers().get(CONTENT_ENCODING) == tag.content_encoding.as_ref())
        .map(|tag| tag.etag.clone());
    let (mut parts, body) = response.into_parts();
    let (etag, body) = match precomputed {
        Some(etag) => {
            // The body is complete bytes from the cache; its exact size
            // hint is what the buffered path would have measured.
            if let Some(len) = body.size_hint().exact() {
                parts.headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
            }
            (etag, body)
        }
        None => {
            let bytes = match to_bytes(body, MAX_BUFFERED_BODY_BYTES).await {
                Ok(bytes) => bytes,
                Err(err) => {
                    tracing::error!(%err, "web response body read failed");
                    return with_cache_control(
                        StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                        UNCACHEABLE_CACHE_CONTROL,
                    );
                }
            };
            parts
                .headers
                .insert(CONTENT_LENGTH, HeaderValue::from(bytes.len()));
            (strong_etag(&bytes), Body::from(bytes))
        }
    };
    parts.headers.insert(ETAG, etag.clone());
    parts
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    ensure_vary_accept_encoding(&mut parts.headers);

    if if_none_match.is_some_and(|value| if_none_match_hits(&value, &etag)) {
        let mut not_modified = StatusCode::NOT_MODIFIED.into_response();
        let headers = not_modified.headers_mut();
        for name in [ETAG, CACHE_CONTROL, VARY] {
            for value in parts.headers.get_all(&name) {
                headers.append(name.clone(), value.clone());
            }
        }
        return not_modified;
    }

    Response::from_parts(parts, body)
}

pub(super) fn with_cache_control(mut response: Response, value: &'static str) -> Response {
    let headers = response.headers_mut();
    headers.remove(ETAG);
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(value));
    response
}

fn requested_version(query: Option<&str>) -> Option<i64> {
    query?
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == "v")
        .and_then(|(_, value)| value.parse::<i64>().ok())
}

/// A strong ETag: the first 16 bytes of SHA-256 over the wire bytes, hex.
/// The API cache digests precompressed values with this same function.
pub(crate) fn strong_etag(bytes: &[u8]) -> HeaderValue {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut tag = [b'"'; 34];
    let (pairs, _) = tag[1..33].as_chunks_mut::<2>();
    for (pair, &byte) in pairs.iter_mut().zip(&digest[..16]) {
        pair[0] = HEX[(byte >> 4) as usize];
        pair[1] = HEX[(byte & 15) as usize];
    }
    HeaderValue::from_bytes(&tag).expect("hex etag is a valid header value")
}

/// `If-None-Match` uses weak comparison (RFC 9110 §13.1.2): a `W/` prefix
/// on the client's copy still matches.
fn if_none_match_hits(value: &HeaderValue, etag: &HeaderValue) -> bool {
    let (Ok(value), Ok(etag)) = (value.to_str(), etag.to_str()) else {
        return false;
    };
    value.split(',').map(str::trim).any(|candidate| {
        candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
    })
}

fn ensure_vary_accept_encoding(headers: &mut HeaderMap) {
    let present = headers.get_all(VARY).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value
                .split(',')
                .any(|name| name.trim().eq_ignore_ascii_case("accept-encoding"))
        })
    });
    if !present {
        headers.append(VARY, HeaderValue::from_static("accept-encoding"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::access_log::ProxyTrust;
    use crate::api::cache::ApiCache;
    use crate::api::handler::web::tests::{
        NORMAL_EVENT, WORLD_BLOOM_EVENT, test_state, test_state_with_cache,
    };
    use crate::api::json::EncodedJson;
    use crate::api::router::build_router;
    use crate::cache_epoch::finish_event_update;
    use crate::config::ApiCacheConfig;
    use crate::model::enums::SekaiServerRegion;
    use axum::Router;
    use axum::routing::get;
    use bytes::Bytes;
    use std::sync::Arc;
    use tower::ServiceExt;

    fn trust() -> Arc<ProxyTrust> {
        let (trust, invalid) = ProxyTrust::from_config(false, &[], "X-Forwarded-For", 1.0, 1000);
        assert!(invalid.is_empty());
        Arc::new(trust)
    }

    async fn get_with(router: &Router, uri: &str, headers: &[(&str, &str)]) -> Response {
        let mut request = Request::builder().uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
        response
            .headers()
            .get(name)
            .map(|value| value.to_str().unwrap())
    }

    async fn body(response: Response) -> Bytes {
        to_bytes(response.into_body(), usize::MAX).await.unwrap()
    }

    /// Runs `f` on a current-thread runtime with a large stack, like the
    /// router tests: the full handler futures are deep in debug builds.
    fn run<F>(f: impl FnOnce() -> F + Send + 'static)
    where
        F: std::future::Future<Output = ()>,
    {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(f())
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn parses_versions_and_matches_if_none_match() {
        assert_eq!(requested_version(None), None);
        assert_eq!(requested_version(Some("interval=60&v=42")), Some(42));
        assert_eq!(requested_version(Some("v=abc&interval=60")), None);
        assert_eq!(requested_version(Some("vv=1&_t=2")), None);

        let etag = strong_etag(b"payload");
        assert_eq!(etag, "\"239f59ed55e737c77147cf55ad0c1b03\"");
        assert_ne!(etag, strong_etag(b"payload2"));
        let tag = etag.to_str().unwrap().to_owned();
        assert_eq!(tag.len(), 34);
        for value in [
            tag.clone(),
            format!("W/{tag}"),
            format!("\"other\", {tag}"),
            "*".to_owned(),
        ] {
            assert!(
                if_none_match_hits(&HeaderValue::from_str(&value).unwrap(), &etag),
                "{value}"
            );
        }
        assert!(!if_none_match_hits(
            &HeaderValue::from_static("\"other\""),
            &etag
        ));
    }

    fn epoch_router() -> Router {
        Router::new()
            .route(
                "/api/v2/web/versioned",
                get(|| async {
                    EncodedJson::identity(Bytes::from_static(br#"{"n":1}"#)).at_epoch(Some(7))
                }),
            )
            .route(
                "/api/v2/web/unversioned",
                get(|| async { EncodedJson::identity(Bytes::from_static(br#"{"n":2}"#)) }),
            )
            .route(
                "/api/v2/cloud/other",
                get(|| async { EncodedJson::identity(Bytes::from_static(br#"{"n":3}"#)) }),
            )
            .layer(axum::middleware::from_fn(web_cache_headers))
    }

    fn precomputed_router() -> Router {
        use tower_http::compression::CompressionLayer;
        const GZIP_BODY: &[u8] = b"not really gzip but served as such, long enough to compress";
        const PLAIN_BODY: &[u8] =
            br#"{"n":1,"padding":"................................................"}"#;
        Router::new()
            .route(
                "/api/v2/web/gzip",
                get(|| async {
                    EncodedJson::gzip(Bytes::from_static(GZIP_BODY))
                        .with_etag(Some(strong_etag(GZIP_BODY)))
                }),
            )
            .route(
                "/api/v2/web/wrong-tag",
                get(|| async {
                    EncodedJson::gzip(Bytes::from_static(GZIP_BODY))
                        .with_etag(Some(HeaderValue::from_static("\"stale\"")))
                }),
            )
            .route(
                "/api/v2/web/plain",
                get(|| async {
                    EncodedJson::identity(Bytes::from_static(PLAIN_BODY))
                        .with_etag(Some(strong_etag(PLAIN_BODY)))
                }),
            )
            .layer(CompressionLayer::new())
            .layer(axum::middleware::from_fn(web_cache_headers))
    }

    #[tokio::test]
    async fn precomputed_etags_are_used_verbatim_and_answer_304() {
        let router = precomputed_router();
        let body_bytes = b"not really gzip but served as such, long enough to compress";
        let expected = strong_etag(body_bytes);

        let response = get_with(&router, "/api/v2/web/gzip", &[("accept-encoding", "gzip")]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header(&response, "etag"), Some(expected.to_str().unwrap()));
        assert_eq!(header(&response, "content-encoding"), Some("gzip"));
        assert_eq!(header(&response, "cache-control"), Some(LIVE_CACHE_CONTROL));
        assert_eq!(header(&response, "vary"), Some("accept-encoding"));
        assert_eq!(
            header(&response, "content-length"),
            Some(body_bytes.len().to_string().as_str())
        );
        assert_eq!(body(response).await, Bytes::from_static(body_bytes));

        let not_modified = get_with(
            &router,
            "/api/v2/web/gzip",
            &[
                ("accept-encoding", "gzip"),
                ("if-none-match", expected.to_str().unwrap()),
            ],
        )
        .await;
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            header(&not_modified, "etag"),
            Some(expected.to_str().unwrap())
        );
        assert!(body(not_modified).await.is_empty());

        // The tag is trusted as given: the layer never rehashes a body
        // whose encoding still matches, so the cache must digest the
        // exact wire bytes (which the cache tests pin).
        let wrong = get_with(&router, "/api/v2/web/wrong-tag", &[]).await;
        assert_eq!(header(&wrong, "etag"), Some("\"stale\""));
    }

    #[tokio::test]
    async fn precomputed_etag_is_dropped_when_the_body_was_re_encoded() {
        let router = precomputed_router();
        let plain = br#"{"n":1,"padding":"................................................"}"#;
        let precomputed = strong_etag(plain);

        // No compression negotiated: identity bytes, precomputed tag holds.
        let identity = get_with(&router, "/api/v2/web/plain", &[]).await;
        assert!(header(&identity, "content-encoding").is_none());
        assert_eq!(
            header(&identity, "etag"),
            Some(precomputed.to_str().unwrap())
        );
        assert_eq!(
            header(&identity, "content-length"),
            Some(plain.len().to_string().as_str())
        );

        // The compression layer gzips the identity body: the tag made for
        // the plain bytes no longer describes the wire bytes and the layer
        // hashes what it actually sends.
        let compressed =
            get_with(&router, "/api/v2/web/plain", &[("accept-encoding", "gzip")]).await;
        assert_eq!(header(&compressed, "content-encoding"), Some("gzip"));
        let etag = header(&compressed, "etag").unwrap().to_owned();
        assert_ne!(etag, precomputed.to_str().unwrap());
        let wire = body(compressed).await;
        assert_eq!(etag, strong_etag(&wire).to_str().unwrap());
    }

    #[tokio::test]
    async fn immutable_only_when_v_matches_the_served_epoch() {
        let router = epoch_router();
        for (uri, expected) in [
            ("/api/v2/web/versioned?v=7", VERSIONED_CACHE_CONTROL),
            (
                "/api/v2/web/versioned?interval=60&v=7",
                VERSIONED_CACHE_CONTROL,
            ),
            // A stale (or future) v still gets the current bytes, but only
            // with the short lifetime.
            ("/api/v2/web/versioned?v=6", LIVE_CACHE_CONTROL),
            ("/api/v2/web/versioned?v=8", LIVE_CACHE_CONTROL),
            ("/api/v2/web/versioned", LIVE_CACHE_CONTROL),
            ("/api/v2/web/unversioned?v=7", LIVE_CACHE_CONTROL),
        ] {
            let response = get_with(&router, uri, &[]).await;
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            assert_eq!(header(&response, "cache-control"), Some(expected), "{uri}");
        }
        let versioned = get_with(&router, "/api/v2/web/versioned?v=7", &[]).await;
        let stale = get_with(&router, "/api/v2/web/versioned?v=6", &[]).await;
        assert_eq!(header(&versioned, "etag"), header(&stale, "etag"));
        assert_eq!(body(versioned).await, body(stale).await);

        // Non-web routes are left alone.
        let cloud = get_with(&router, "/api/v2/cloud/other", &[]).await;
        assert!(header(&cloud, "etag").is_none());
        assert!(header(&cloud, "cache-control").is_none());
    }

    #[test]
    fn web_routes_get_etags_and_answer_if_none_match_with_304() {
        run(|| async {
            let router = build_router(test_state(true).await, trust());
            // A pinned `at` keeps the (uncached) overview byte-stable.
            let uri = format!(
                "/api/v2/web/events/jp/{NORMAL_EVENT}/leaderboards/total/overview?interval=60&at=1710000060"
            );
            let first = get_with(&router, &uri, &[]).await;
            assert_eq!(first.status(), StatusCode::OK);
            assert_eq!(header(&first, "cache-control"), Some(LIVE_CACHE_CONTROL));
            assert_eq!(header(&first, "vary"), Some("accept-encoding"));
            let etag = header(&first, "etag").unwrap().to_owned();
            assert!(etag.starts_with('"') && etag.ends_with('"'));
            let length: usize = header(&first, "content-length").unwrap().parse().unwrap();
            let first_body = body(first).await;
            assert_eq!(first_body.len(), length);

            // `v` never reaches the cache key or the payload.
            let versioned = get_with(&router, &format!("{uri}&v=12345"), &[]).await;
            assert_eq!(header(&versioned, "etag"), Some(etag.as_str()));
            assert_eq!(
                header(&versioned, "cache-control"),
                Some(LIVE_CACHE_CONTROL)
            );
            assert_eq!(body(versioned).await, first_body);

            let not_modified = get_with(&router, &uri, &[("if-none-match", &etag)]).await;
            assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
            assert_eq!(header(&not_modified, "etag"), Some(etag.as_str()));
            assert_eq!(
                header(&not_modified, "cache-control"),
                Some(LIVE_CACHE_CONTROL)
            );
            assert_eq!(header(&not_modified, "vary"), Some("accept-encoding"));
            assert!(body(not_modified).await.is_empty());

            let weak = format!("\"nope\", W/{etag}");
            let weak_hit = get_with(&router, &uri, &[("if-none-match", &weak)]).await;
            assert_eq!(weak_hit.status(), StatusCode::NOT_MODIFIED);
            let miss = get_with(&router, &uri, &[("if-none-match", "\"nope\"")]).await;
            assert_eq!(miss.status(), StatusCode::OK);

            // Every representation has its own tag: the compressed bytes
            // are what gets hashed.
            let search = format!(
                "/api/v2/web/events/jp/{NORMAL_EVENT}/leaderboards/total/users/search?name=Alpha"
            );
            let plain = get_with(&router, &search, &[]).await;
            let gzip = get_with(&router, &search, &[("accept-encoding", "gzip")]).await;
            assert_eq!(plain.status(), StatusCode::OK);
            assert_eq!(gzip.status(), StatusCode::OK);
            if header(&gzip, "content-encoding").is_some() {
                assert_ne!(header(&plain, "etag"), header(&gzip, "etag"));
                let gzip_etag = header(&gzip, "etag").unwrap().to_owned();
                let revalidated = get_with(
                    &router,
                    &search,
                    &[("accept-encoding", "gzip"), ("if-none-match", &gzip_etag)],
                )
                .await;
                assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
            }
        });
    }

    #[test]
    fn private_and_error_responses_are_never_stored() {
        run(|| async {
            let state = test_state(true).await;
            let router = build_router(state, trust());
            let base = format!("/api/v2/web/events/jp/{NORMAL_EVENT}/leaderboards");
            for (path, status) in [
                // Raw-UID lookups answer with the UID itself.
                (format!("{base}/total/details/user/100"), StatusCode::OK),
                (
                    format!("{base}/total/details/user/100?idType=uid"),
                    StatusCode::OK,
                ),
                (
                    format!("{base}/total/check-room?userId=100"),
                    StatusCode::OK,
                ),
                // The private group, even when it refuses.
                (
                    format!("{base}/total/private/details/user/100"),
                    StatusCode::UNAUTHORIZED,
                ),
            ] {
                let response = get_with(&router, &path, &[]).await;
                assert_eq!(response.status(), status, "{path}");
                assert_eq!(
                    header(&response, "cache-control"),
                    Some(PRIVATE_CACHE_CONTROL),
                    "{path}"
                );
                assert!(header(&response, "etag").is_none(), "{path}");
                let head = router
                    .clone()
                    .oneshot(Request::head(&path).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(head.status(), status, "{path}");
                assert_eq!(
                    header(&head, "cache-control"),
                    Some(PRIVATE_CACHE_CONTROL),
                    "{path}"
                );
                assert!(body(head).await.is_empty());
            }

            let missing = get_with(&router, &format!("{base}/total/details/rank/0"), &[]).await;
            assert!(missing.status().is_client_error());
            assert_eq!(
                header(&missing, "cache-control"),
                Some(UNCACHEABLE_CACHE_CONTROL)
            );
            assert!(header(&missing, "etag").is_none());
        });
    }

    #[test]
    fn leaderboard_http_contract_for_both_scopes() {
        run(|| async {
            let state = test_state(true).await;
            let router = build_router(state.clone(), trust());
            for (event, scope, score) in [
                (NORMAL_EVENT, "total", 1300),
                (WORLD_BLOOM_EVENT, "world-bloom/17", 2300),
            ] {
                let uid = state
                    .anonymizer()
                    .public_user_id(SekaiServerRegion::Jp, event, "100");
                let base = format!("/api/v2/web/events/jp/{event}/leaderboards/{scope}");
                for path in [
                    "replay/overview?at=1710000060&interval=60",
                    "details/rank/1?at=1710000060&interval=60&includeTrace=true&includePlayerTrace=true",
                    "users/search?name=Alpha",
                ] {
                    let uri = format!("{base}/{path}");
                    let response = get_with(&router, &uri, &[]).await;
                    assert_eq!(response.status(), StatusCode::OK, "{uri}");
                    assert_eq!(header(&response, "cache-control"), Some(LIVE_CACHE_CONTROL));
                    let data: serde_json::Value =
                        sonic_rs::from_slice(&body(response).await).unwrap();
                    if path.starts_with("users/") {
                        assert_eq!(data["items"][0]["userId"], uid);
                        assert_eq!(data["items"][0]["name"], "Alpha");
                        continue;
                    }
                    assert_eq!(data["meta"]["scope"], scope);
                    assert_eq!(data["windowEnd"], 1_710_000_060);
                    let item = if path.starts_with("details/") {
                        for field in ["rankTrace", "playerTrace"] {
                            assert_eq!(data[field].as_array().unwrap().len(), 2);
                            assert_eq!(data[field][0]["userId"], uid);
                        }
                        &data["current"]
                    } else {
                        &data["topRankings"][0]
                    };
                    assert_eq!(item["rankData"]["userId"], uid);
                    assert_eq!(item["rankData"]["score"], score);
                }
            }
        });
    }

    #[test]
    fn web_privacy_precedes_local_and_shared_response_caches() {
        run(|| async {
            let Ok(url) = std::env::var("HARUKI_COVERAGE_REDIS_URL") else {
                return;
            };
            let conn = redis::aio::ConnectionManager::new(redis::Client::open(url).unwrap())
                .await
                .unwrap();
            let cache = || {
                ApiCache::new(
                    vec![conn.clone()],
                    ApiCacheConfig {
                        enabled: true,
                        latest_rank_ttl_secs: 60,
                        local_value_ttl_ms: 60_000,
                        ..Default::default()
                    },
                )
            };
            let shared = cache();
            let on = build_router(
                test_state_with_cache(true, Some(shared.clone())).await,
                trust(),
            );
            let off = build_router(test_state_with_cache(false, Some(shared)).await, trust());
            let other = test_state_with_cache(false, Some(cache())).await;
            let proxy = crate::api::router::web_v2_routes(&other, trust()).with_state(other);
            for scope in [
                format!("{NORMAL_EVENT}/leaderboards/total"),
                format!("{WORLD_BLOOM_EVENT}/leaderboards/world-bloom/17"),
            ] {
                for path in ["users/search?name=Alpha", "replay/overview?at=1710000060"] {
                    let uri = format!("/api/v2/web/events/jp/{scope}/{path}");
                    assert_eq!(
                        get_with(&on, &uri, &[]).await.status(),
                        StatusCode::OK,
                        "{uri}"
                    );
                    for router in [&off, &proxy] {
                        let response = get_with(router, &uri, &[]).await;
                        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
                        assert!(
                            String::from_utf8(body(response).await.to_vec())
                                .unwrap()
                                .contains("privacy.uid_anonymization.enabled")
                        );
                    }
                }
            }
        });
    }

    #[test]
    fn versioned_parts_are_immutable_epoch_pure_and_consistent() {
        run(|| async {
            let Ok(url) = std::env::var("HARUKI_COVERAGE_REDIS_URL") else {
                return;
            };
            let client = redis::Client::open(url).unwrap();
            let mut conn = redis::aio::ConnectionManager::new(client).await.unwrap();
            let cache = ApiCache::new(
                vec![conn.clone()],
                ApiCacheConfig {
                    enabled: true,
                    precompress_min_bytes: 1,
                    // Short TTLs so a version is recomputed within the test.
                    latest_rank_ttl_secs: 1,
                    local_value_ttl_ms: 100,
                    ..ApiCacheConfig::default()
                },
            );
            let state = test_state_with_cache(true, Some(cache)).await;
            let router = build_router(state, trust());
            let epoch = finish_event_update(&mut conn, SekaiServerRegion::Jp, NORMAL_EVENT)
                .await
                .unwrap();
            let wb_epoch = finish_event_update(&mut conn, SekaiServerRegion::Jp, WORLD_BLOOM_EVENT)
                .await
                .unwrap();
            let base = format!("/api/v2/web/events/jp/{NORMAL_EVENT}/leaderboards/total");
            let part = |name: &str, v: i64| format!("{base}/{name}?interval=60&v={v}");
            let gzip = [("accept-encoding", "gzip, br")];

            // Fresh fetch (accepted into the cache), then a cache hit. The
            // precomputed tag on both is the digest of the gzip wire bytes,
            // exactly what hashing the body would give, and answers 304.
            let mut first = Vec::new();
            for name in ["top100", "borders", "growth"] {
                let mut tags = Vec::new();
                for _ in 0..2 {
                    let response = get_with(&router, &part(name, epoch), &gzip).await;
                    assert_eq!(response.status(), StatusCode::OK, "{name}");
                    assert_eq!(header(&response, "content-encoding"), Some("gzip"));
                    assert_eq!(
                        header(&response, "cache-control"),
                        Some(VERSIONED_CACHE_CONTROL),
                        "{name}"
                    );
                    assert!(
                        response.extensions().get::<PrecomputedEtag>().is_some(),
                        "{name}"
                    );
                    let etag = header(&response, "etag").unwrap().to_owned();
                    let length: usize = header(&response, "content-length")
                        .unwrap()
                        .parse()
                        .unwrap();
                    let wire = body(response).await;
                    assert_eq!(wire.len(), length, "{name}");
                    assert_eq!(etag, strong_etag(&wire).to_str().unwrap(), "{name}");
                    tags.push(etag);
                }
                assert_eq!(tags[0], tags[1], "{name}");
                let revalidated = get_with(
                    &router,
                    &part(name, epoch),
                    &[("accept-encoding", "gzip, br"), ("if-none-match", &tags[0])],
                )
                .await;
                assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED, "{name}");
                let plain = get_with(&router, &part(name, epoch), &[]).await;
                // Identity bodies are served too, but never immutable.
                assert_eq!(header(&plain, "cache-control"), Some(LIVE_CACHE_CONTROL));
                first.push((name, body(plain).await));
            }

            // All parts of one version share one as-of time: the newest
            // sample, not the wall clock.
            let metas: Vec<serde_json::Value> = first
                .iter()
                .map(|(_, bytes)| {
                    serde_json::from_slice::<serde_json::Value>(bytes).unwrap()["meta"].clone()
                })
                .collect();
            assert!(metas.windows(2).all(|pair| pair[0] == pair[1]), "{metas:?}");
            let as_of = metas[0]["fetchedAt"].as_i64().unwrap();
            assert!(as_of < chrono::Utc::now().timestamp() - 3600, "{as_of}");
            let growth: serde_json::Value = serde_json::from_slice(&first[2].1).unwrap();
            assert_eq!(growth["windowEnd"].as_i64(), Some(as_of));
            assert!(growth.get("status").is_none());

            // Recomputed at a later wall time (past every TTL): the same
            // version yields the same bytes and the same tags.
            tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
            for (name, bytes) in &first {
                let again = get_with(&router, &part(name, epoch), &[]).await;
                assert_eq!(&body(again).await, bytes, "{name}");
            }

            // The wall-clock overview never claims a version.
            let overview = get_with(
                &router,
                &format!("{base}/overview?interval=60&v={epoch}"),
                &gzip,
            )
            .await;
            assert_eq!(overview.status(), StatusCode::OK);
            assert_eq!(header(&overview, "cache-control"), Some(LIVE_CACHE_CONTROL));
            // Nor does the live status.
            let status = get_with(&router, &format!("{base}/status?v={epoch}"), &gzip).await;
            assert_eq!(status.status(), StatusCode::OK);
            assert_eq!(header(&status, "cache-control"), Some(LIVE_CACHE_CONTROL));

            // No samples yet (World Link chapter 99 has none): the read is
            // not pinned to a cut, so even the current `v` stays short-lived.
            let unpinned = get_with(
                &router,
                &format!(
                    "/api/v2/web/events/jp/{WORLD_BLOOM_EVENT}/leaderboards/world-bloom/99/top100?interval=60&v={wb_epoch}"
                ),
                &gzip,
            )
            .await;
            assert_eq!(unpinned.status(), StatusCode::OK);
            assert_eq!(header(&unpinned, "cache-control"), Some(LIVE_CACHE_CONTROL));
            let pinned = get_with(
                &router,
                &format!(
                    "/api/v2/web/events/jp/{WORLD_BLOOM_EVENT}/leaderboards/world-bloom/17/top100?interval=60&v={wb_epoch}"
                ),
                &gzip,
            )
            .await;
            assert_eq!(
                header(&pinned, "cache-control"),
                Some(VERSIONED_CACHE_CONTROL)
            );

            let stale = get_with(&router, &part("top100", epoch - 1), &gzip).await;
            assert_eq!(header(&stale, "cache-control"), Some(LIVE_CACHE_CONTROL));

            // After the next write the old version is no longer vouched for.
            let next = finish_event_update(&mut conn, SekaiServerRegion::Jp, NORMAL_EVENT)
                .await
                .unwrap();
            assert_eq!(next, epoch + 1);
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let old = get_with(&router, &part("top100", epoch), &gzip).await;
            assert_eq!(header(&old, "cache-control"), Some(LIVE_CACHE_CONTROL));
            let new = get_with(&router, &part("top100", next), &gzip).await;
            assert_eq!(header(&new, "cache-control"), Some(VERSIONED_CACHE_CONTROL));
        });
    }
}
