use std::sync::Arc;

use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, StatusCode, header::CACHE_CONTROL};
use axum::response::IntoResponse;

use crate::api::access_log::ProxyTrust;
pub use crate::api::identity::{resolve_trusted_subject, unauthorized};
use crate::api::json::Json;
pub use crate::api::ticket_store::{WsTicket, WsTicketResponse, WsTicketStore};

pub async fn issue_ticket(
    axum::extract::State((state, trust)): axum::extract::State<(WsTicketStore, Arc<ProxyTrust>)>,
    connect_info: ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let subject = resolve_trusted_subject(&headers, &trust, peer_from_connect_info(connect_info));
    let Some(subject) = subject else {
        return unauthorized().into_response();
    };

    let response = match state.issue(subject).await {
        Some(ticket) => Json(ticket).into_response(),
        None => (
            StatusCode::TOO_MANY_REQUESTS,
            "websocket ticket limit reached",
        )
            .into_response(),
    };
    (
        [(CACHE_CONTROL, super::http_cache::PRIVATE_CACHE_CONTROL)],
        response,
    )
        .into_response()
}

pub fn peer_from_connect_info(
    connect_info: ConnectInfo<std::net::SocketAddr>,
) -> Option<std::net::SocketAddr> {
    Some(connect_info.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};
    use axum::response::IntoResponse;
    use std::net::{IpAddr, SocketAddr};

    fn trust(enabled: bool, cidrs: &[&str]) -> ProxyTrust {
        let owned: Vec<String> = cidrs.iter().map(|value| (*value).to_owned()).collect();
        let (trust, bad) = ProxyTrust::from_config(enabled, &owned, "X-Forwarded-For", 1.0, 1000);
        assert!(bad.is_empty(), "unparseable cidrs in test: {bad:?}");
        trust
    }

    #[test]
    fn trusted_subject_requires_trusted_peer_when_proxy_trust_is_enabled() {
        let trust = trust(true, &["127.0.0.0/8"]);
        let mut headers = HeaderMap::new();
        headers.insert("x-oathkeeper-subject", HeaderValue::from_static("user-1"));

        assert_eq!(
            resolve_trusted_subject(
                &headers,
                &trust,
                Some(SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 3456)),
            ),
            Some("user-1".to_owned()),
        );
        assert_eq!(
            resolve_trusted_subject(
                &headers,
                &trust,
                Some(SocketAddr::new(IpAddr::from([8, 8, 8, 8]), 3456)),
            ),
            None,
        );
    }

    #[tokio::test]
    async fn ticket_handler_uses_trusted_identity_and_disables_caching() {
        let store = WsTicketStore::default();
        assert_eq!(unauthorized().0, StatusCode::UNAUTHORIZED);

        let trust = Arc::new(trust(true, &["127.0.0.1"]));
        let mut headers = HeaderMap::new();
        headers.insert("x-oathkeeper-subject", HeaderValue::from_static("user-2"));
        let peer = SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 1234);
        assert_eq!(peer_from_connect_info(ConnectInfo(peer)), Some(peer));
        let response = issue_ticket(
            axum::extract::State((store, trust)),
            ConnectInfo(peer),
            headers,
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CACHE_CONTROL], "private, no-store");
    }
}
