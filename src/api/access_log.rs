//! Access-log middleware. Format mirrors fiber's
//! `${time} | ${status} | ${latency} | ${ip} | ${method} ${path}`
//! so existing log-shipping pipelines keep working unchanged.
//!
//! IP resolution honours `enable_trust_proxy` / `trusted_proxies` /
//! `proxy_header` from `BackendConfig`. When trust-proxy is on and the
//! TCP peer is inside one of the configured CIDRs, the configured
//! `proxy_header` (default `X-Forwarded-For`) is consulted first, then
//! `X-Real-IP`, then `Forwarded`; otherwise the peer address is used
//! verbatim. Header values are taken as the **leftmost** comma-separated
//! token, matching fiber's behaviour.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ConnectInfo;
use axum::extract::Request;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::Response;
use chrono::Local;
use ipnet::IpNet;

use crate::api::stats::{ACCESS_STATS, incr};

#[derive(Debug, Clone)]
pub struct ProxyTrust {
    pub enabled: bool,
    pub trusted: Vec<IpNet>,
    /// Lower-cased header name to honour first when the peer is trusted.
    pub primary_header: String,
    pub sample_rate: f64,
    pub slow_threshold: Duration,
    /// Set when the identity proxy must also present a shared secret.
    pub identity_secret: Option<IdentitySecret>,
}

/// The `X-Auth-Proxy-Secret` value an identity proxy must send.
#[derive(Clone)]
pub struct IdentitySecret(Arc<str>);

impl IdentitySecret {
    pub const HEADER: &str = "x-auth-proxy-secret";

    /// True when the request carries the secret exactly once.
    pub fn vouches_for(&self, headers: &HeaderMap) -> bool {
        let mut values = headers.get_all(Self::HEADER).iter();
        let (Some(value), None) = (values.next(), values.next()) else {
            return false;
        };
        value
            .to_str()
            .is_ok_and(|value| crate::auth::token_matches(value, &self.0))
    }
}

impl std::fmt::Debug for IdentitySecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IdentitySecret(..)")
    }
}

impl ProxyTrust {
    pub fn from_config(
        enabled: bool,
        trusted_cidrs: &[String],
        proxy_header: &str,
        sample_rate: f64,
        slow_threshold_ms: u64,
    ) -> (Self, Vec<String>) {
        let mut parsed = Vec::with_capacity(trusted_cidrs.len());
        let mut bad = Vec::new();
        for raw in trusted_cidrs {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            match raw.parse::<IpNet>() {
                Ok(net) => parsed.push(net),
                Err(_) => match raw.parse::<IpAddr>() {
                    Ok(ip) => parsed.push(IpNet::from(ip)),
                    Err(_) => bad.push(raw.to_owned()),
                },
            }
        }
        let header = if proxy_header.trim().is_empty() {
            "x-forwarded-for".to_owned()
        } else {
            proxy_header.trim().to_ascii_lowercase()
        };
        (
            ProxyTrust {
                enabled,
                trusted: parsed,
                primary_header: header,
                sample_rate: sample_rate.clamp(0.0, 1.0),
                slow_threshold: Duration::from_millis(slow_threshold_ms),
                identity_secret: None,
            },
            bad,
        )
    }

    /// Requires identity proxies to present `secret`. Blank leaves the check off.
    pub fn with_identity_secret(mut self, secret: &str) -> Self {
        let secret = secret.trim();
        self.identity_secret = (!secret.is_empty()).then(|| IdentitySecret(secret.into()));
        self
    }

    pub fn peer_is_trusted(&self, peer: &IpAddr) -> bool {
        self.trusted.iter().any(|net| net.contains(peer))
    }
}

fn logged_path(uri: &axum::http::Uri) -> String {
    if let Some((prefix, _)) = uri.path().split_once("/details/user/") {
        return format!("{prefix}/details/user/{{user_id}}");
    }
    // Drop the whole query on routes accepting identifiers, including
    // percent-encoded parameter names and repeated keys.
    if matches!(uri.path(), "/ws" | "/ws-ticket")
        || uri.path().ends_with("/check-room")
        || uri.path().ends_with("/users/search")
        || uri.path().starts_with("/api/v2/cloud/")
    {
        return uri.path().to_owned();
    }
    uri.path_and_query()
        .map(|path| path.as_str().to_owned())
        .unwrap_or_else(|| uri.path().to_owned())
}

pub async fn log(State(trust): State<Arc<ProxyTrust>>, req: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = req.method().clone();
    let path = logged_path(req.uri());

    let ip = client_ip(&req, &trust);

    let response = next.run(req).await;

    let status = response.status().as_u16();
    let latency = started.elapsed();
    if !should_log(status, latency, trust.sample_rate, trust.slow_threshold) {
        incr(&ACCESS_STATS.dropped);
        return response;
    }
    if status < 400 && latency < trust.slow_threshold && trust.sample_rate < 1.0 {
        incr(&ACCESS_STATS.sampled);
    }
    incr(&ACCESS_STATS.logged);
    let now = Local::now().format("%Y/%m/%d %H:%M:%S");
    tracing::info!(
        target: "access",
        "{} | {:>3} | {:>10?} | {} | {} {}",
        now, status, latency, ip, method, path
    );
    response
}

fn first_token(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.split(',')
                .next()
                .map(|t| t.trim())
                .filter(|t| !t.is_empty())
                .map(|t| t.to_owned())
        })
}

fn client_ip(req: &Request, trust: &ProxyTrust) -> String {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());

    if trust.enabled && peer.map(|p| trust.peer_is_trusted(&p)).unwrap_or(false) {
        let headers = req.headers();
        if let Some(ip) = first_token(headers, &trust.primary_header) {
            return ip;
        }
        // Common fallbacks the Go version also accepts.
        for h in ["x-real-ip", "forwarded"] {
            if let Some(ip) = first_token(headers, h) {
                return ip;
            }
        }
    }

    peer.map(|p| p.to_string())
        .unwrap_or_else(|| "-".to_owned())
}

fn should_log(status: u16, latency: Duration, sample_rate: f64, slow_threshold: Duration) -> bool {
    if status >= 400 || latency >= slow_threshold {
        return true;
    }
    if sample_rate >= 1.0 {
        return true;
    }
    if sample_rate <= 0.0 {
        return false;
    }
    rand::random::<f64>() < sample_rate
}

#[cfg(test)]
mod tests {
    #[test]
    fn user_detail_logs_omit_game_uid() {
        let uri =
            "/api/v2/web/events/jp/1/leaderboards/total/details/user/123456789?includeTrace=true"
                .parse()
                .unwrap();
        assert_eq!(
            super::logged_path(&uri),
            "/api/v2/web/events/jp/1/leaderboards/total/details/user/{user_id}"
        );
        let overview = "/api/v2/web/events/jp/1/leaderboards/total/overview?interval=60"
            .parse()
            .unwrap();
        assert_eq!(super::logged_path(&overview), overview.to_string());
        let check_room: axum::http::Uri =
            "/api/v2/web/events/jp/1/leaderboards/total/check-room?userId=123456789"
                .parse()
                .unwrap();
        assert_eq!(
            super::logged_path(&check_room),
            "/api/v2/web/events/jp/1/leaderboards/total/check-room"
        );
        assert_eq!(
            super::logged_path(&"/ws?ticket=secret".parse().unwrap()),
            "/ws"
        );
    }

    #[test]
    fn omits_cloud_subjects_and_search_terms_from_logs() {
        for (path, query) in [
            (
                "/api/v2/cloud/events/jp/1/leaderboards/total/sk/query",
                "userId=123456789&interval=60",
            ),
            (
                "/api/v2/cloud/events/jp/1/leaderboards/world-bloom/17/sk/query",
                "user%49d=123456789",
            ),
            (
                "/api/v2/cloud/events/jp/1/leaderboards/total/sk/trace",
                "subject=123456789",
            ),
            (
                "/api/v2/web/events/jp/1/leaderboards/total/users/search",
                "name=someone",
            ),
        ] {
            let uri = format!("{path}?{query}").parse().unwrap();
            assert_eq!(super::logged_path(&uri), path);
        }
    }

    use super::*;
    use axum::body::Body;
    use axum::http::{HeaderName, HeaderValue, Request as HttpRequest};

    fn make_req(peer: &str, headers: &[(&str, &str)]) -> Request {
        let mut req = HttpRequest::builder().uri("/").body(Body::empty()).unwrap();
        for (k, v) in headers {
            let name = HeaderName::from_bytes(k.as_bytes()).unwrap();
            req.headers_mut()
                .insert(name, HeaderValue::from_str(v).unwrap());
        }
        let ip: IpAddr = peer.parse().unwrap();
        let addr = SocketAddr::new(ip, 1234);
        req.extensions_mut().insert(ConnectInfo(addr));
        req
    }

    fn trust(enabled: bool, cidrs: &[&str], header: &str) -> ProxyTrust {
        let owned: Vec<String> = cidrs.iter().map(|s| (*s).to_owned()).collect();
        let (t, bad) = ProxyTrust::from_config(enabled, &owned, header, 1.0, 1000);
        assert!(bad.is_empty(), "unparseable cidrs in test: {bad:?}");
        t
    }

    #[test]
    fn untrusted_peer_ignores_forwarded_header() {
        let t = trust(true, &["10.0.0.0/8"], "X-Forwarded-For");
        let req = make_req("8.8.8.8", &[("x-forwarded-for", "1.2.3.4")]);
        assert_eq!(client_ip(&req, &t), "8.8.8.8");
    }

    #[test]
    fn trusted_peer_uses_forwarded_first_token() {
        let t = trust(true, &["127.0.0.0/8"], "X-Forwarded-For");
        let req = make_req("127.0.0.1", &[("x-forwarded-for", "1.2.3.4, 5.6.7.8")]);
        assert_eq!(client_ip(&req, &t), "1.2.3.4");
    }

    #[test]
    fn trusted_peer_falls_back_to_x_real_ip() {
        let t = trust(true, &["127.0.0.0/8"], "X-Forwarded-For");
        let req = make_req("127.0.0.1", &[("x-real-ip", "9.9.9.9")]);
        assert_eq!(client_ip(&req, &t), "9.9.9.9");
    }

    #[test]
    fn disabled_trust_always_uses_peer() {
        let t = trust(false, &["127.0.0.0/8"], "X-Forwarded-For");
        let req = make_req("127.0.0.1", &[("x-forwarded-for", "1.2.3.4")]);
        assert_eq!(client_ip(&req, &t), "127.0.0.1");
    }

    #[test]
    fn unparseable_cidrs_are_collected_not_panic() {
        let cidrs = vec![
            "10.0.0.0/8".to_owned(),
            "not-a-cidr".to_owned(),
            "::1".to_owned(),
        ];
        let (t, bad) = ProxyTrust::from_config(true, &cidrs, "", 1.0, 1000);
        assert_eq!(t.trusted.len(), 2);
        assert_eq!(bad, vec!["not-a-cidr"]);
        assert_eq!(t.primary_header, "x-forwarded-for"); // empty -> default
    }

    #[test]
    fn ipv6_loopback_in_cidr_works() {
        let t = trust(true, &["::1/128"], "X-Forwarded-For");
        let req = make_req("::1", &[("x-forwarded-for", "1.2.3.4")]);
        assert_eq!(client_ip(&req, &t), "1.2.3.4");
    }

    #[test]
    fn sampling_keeps_errors_and_slow_requests() {
        assert!(should_log(
            500,
            Duration::from_millis(1),
            0.0,
            Duration::from_secs(1)
        ));
        assert!(should_log(
            200,
            Duration::from_secs(2),
            0.0,
            Duration::from_secs(1)
        ));
        assert!(!should_log(
            200,
            Duration::from_millis(1),
            0.0,
            Duration::from_secs(1)
        ));
        assert!(should_log(
            200,
            Duration::from_millis(1),
            1.0,
            Duration::from_secs(1)
        ));
    }
}
