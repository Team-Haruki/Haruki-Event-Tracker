use reqwest::header::{HeaderValue, InvalidHeaderValue};
use reqwest::redirect::Policy;

pub(crate) fn sensitive_header(value: &str) -> Result<HeaderValue, InvalidHeaderValue> {
    let mut header = HeaderValue::from_str(value)?;
    header.set_sensitive(true);
    Ok(header)
}

/// Custom identity and service headers must stay on the configured origin.
pub(crate) fn authenticated_redirects() -> Policy {
    let limited = Policy::limited(10);
    Policy::custom(move |attempt| {
        if attempt
            .previous()
            .first()
            .is_some_and(|initial| initial.origin() == attempt.url().origin())
        {
            limited.redirect(attempt)
        } else {
            attempt.stop()
        }
    })
}

/// Constant-time bearer token check shared by the cloud group and the
/// internal endpoints. Length differences leak nothing useful here (tokens
/// are random and fixed-length in practice) but are still folded in.
pub fn token_matches(candidate: &str, expected: &str) -> bool {
    let a = candidate.as_bytes();
    let b = expected.as_bytes();
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0 && !expected.is_empty()
}

pub fn bearer_token(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_headers_preserve_the_value_but_hide_it_in_debug() {
        let header = sensitive_header("fixture-credential").unwrap();
        assert_eq!(header, "fixture-credential");
        assert!(header.is_sensitive());
        assert!(!format!("{header:?}").contains("fixture-credential"));
    }

    #[tokio::test]
    async fn authenticated_redirects_follow_local_paths_and_stop_at_an_origin_change() {
        use axum::{Router, response::Redirect, routing::get};
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", server.local_addr().unwrap());
        let destination = format!("http://{}/end", other.local_addr().unwrap());
        let router = Router::new()
            .route("/start", get(|| async { Redirect::temporary("/local") }))
            .route(
                "/local",
                get(|| async move { Redirect::temporary(&destination) }),
            );
        let task = tokio::spawn(async move { axum::serve(server, router).await.unwrap() });
        let response = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(3))
            .redirect(authenticated_redirects())
            .build()
            .unwrap()
            .get(format!("{origin}/start"))
            .send()
            .await
            .unwrap();
        task.abort();
        assert_eq!(response.url().path(), "/local");
        assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
    }

    #[test]
    fn token_comparison_rejects_empty_and_mismatched() {
        assert!(token_matches("abc", "abc"));
        assert!(!token_matches("abc", "abd"));
        assert!(!token_matches("ab", "abc"));
        assert!(!token_matches("", ""));
        let mut headers = axum::http::HeaderMap::new();
        assert!(bearer_token(&headers).is_none());
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer  tok ".parse().unwrap(),
        );
        assert_eq!(bearer_token(&headers), Some("tok"));
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Basic x".parse().unwrap(),
        );
        assert!(bearer_token(&headers).is_none());
    }
}
