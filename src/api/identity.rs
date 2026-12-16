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

#[cfg(test)]
mod tests {
    use super::*;

    fn subject(pairs: &[(&'static str, &'static str)]) -> Option<String> {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, value.parse().unwrap());
        }
        resolve_oathkeeper_subject(&headers)
    }

    #[test]
    fn a_subject_needs_every_identity_header_to_agree() {
        // What the gateway sends: one subject, the client's `X-User-Id` blanked.
        let gateway = [("x-user-id", ""), ("x-kratos-identity-id", "id-1")];
        assert_eq!(subject(&gateway).as_deref(), Some("id-1"));
        assert_eq!(
            subject(&[("x-user", " id-1 "), ("x-kratos-identity-id", "id-1")]).as_deref(),
            Some("id-1")
        );
        // A proxy forwards headers it does not set, so a client can add one.
        for forged in ["x-authenticated-userid", "x-ory-subject", "x-user"] {
            assert_eq!(subject(&[(forged, "id-2"), gateway[1]]), None, "{forged}");
        }
        assert_eq!(
            subject(&[
                ("x-kratos-identity-id", "id-1"),
                ("x-kratos-identity-id", "id-2")
            ]),
            None
        );
        assert_eq!(subject(&[("x-user-id", "")]), None);
        assert_eq!(subject(&[("x-user-name", "someone")]), None);
    }
}
