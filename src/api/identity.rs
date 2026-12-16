//! Shared identity handling for authenticated HTTP and WebSocket requests.

use axum::http::{HeaderMap, StatusCode};

use crate::api::access_log::ProxyTrust;

#[derive(Debug, Clone)]
pub struct PrivateSubject(pub String);

const OATHKEEPER_SUBJECT_HEADERS: &[&str] = &[
    "x-user-id",
    "x-authenticated-userid",
    "x-authenticated-user-id",
    "x-oathkeeper-subject",
    "x-ory-subject",
    "x-kratos-identity-id",
    "x-user",
];

pub fn resolve_oathkeeper_subject(headers: &HeaderMap) -> Option<String> {
    let mut subject = None;
    for name in OATHKEEPER_SUBJECT_HEADERS {
        for value in headers.get_all(*name) {
            let value = value.to_str().ok()?.trim();
            if value.is_empty() {
                continue;
            }
            if subject.is_some_and(|expected| expected != value) {
                return None;
            }
            subject = Some(value);
        }
    }
    subject.map(str::to_owned)
}

pub fn resolve_trusted_subject(
    headers: &HeaderMap,
    trust: &ProxyTrust,
    peer: Option<std::net::SocketAddr>,
) -> Option<String> {
    if !trust.enabled || !trust.peer_is_trusted(&peer?.ip()) {
        return None;
    }

    resolve_oathkeeper_subject(headers)
}

pub fn unauthorized() -> (StatusCode, &'static str) {
    (StatusCode::UNAUTHORIZED, "login required")
}
