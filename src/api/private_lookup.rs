use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use sonic_rs::JsonValueTrait;

use crate::auth::{authenticated_redirects, sensitive_header};
use crate::config::ToolboxConfig;
use crate::model::enums::SekaiServerRegion;

#[derive(Clone)]
pub struct PrivateLookupVerifier {
    base_url: String,
    lookup: Lookup,
    client: reqwest::Client,
    bound: Arc<Mutex<BoundUserCache>>,
}

/// How Toolbox is asked. The configuration decides once at start. A failed
/// binding check never falls back to the user profile.
#[derive(Clone)]
enum Lookup {
    /// One yes or no about one account, with Tracker's own token.
    BindingCheck,
    /// The profile of the user, asked like the identity proxy does. Used until
    /// `toolbox.binding_check_token` is set.
    UserProfile {
        auth_proxy_secret: Option<HeaderValue>,
    },
}

const BINDING_CHECK_PATH: &str = "/internal/event-tracker/binding-check";

/// For the whole exchange with Toolbox, either way. A private lookup waits for
/// it, so a Toolbox that hangs has to become a 503.
const TOOLBOX_TIMEOUT: Duration = Duration::from_secs(5);
const TOOLBOX_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Serialize)]
struct BindingCheckRequest<'a> {
    identity_id: &'a str,
    server: SekaiServerRegion,
    game_user_id: &'a str,
}

#[derive(Deserialize)]
struct BindingCheckResponse {
    bound: bool,
}

/// Positive `verify_bound_user` answers, reused for a TTL so a viewer's
/// every push (each private detail refresh and WebSocket frame) doesn't
/// cost Toolbox a lookup. Rejections are never stored: a binding
/// that was just made shows up on the next request, an unbinding within a
/// TTL.
struct BoundUserCache {
    ttl: Duration,
    max_entries: usize,
    entries: HashMap<BoundUserKey, Instant>,
}

type BoundUserKey = (String, SekaiServerRegion, String);

impl BoundUserCache {
    fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries,
            entries: HashMap::new(),
        }
    }

    fn is_bound(&mut self, key: &BoundUserKey, now: Instant) -> bool {
        match self.entries.get(key) {
            Some(verified_at) if now.duration_since(*verified_at) < self.ttl => true,
            Some(_) => {
                self.entries.remove(key);
                false
            }
            None => false,
        }
    }

    fn insert(&mut self, key: BoundUserKey, now: Instant) {
        if self.ttl.is_zero() || self.max_entries == 0 {
            return;
        }
        if self.entries.len() >= self.max_entries && !self.entries.contains_key(&key) {
            let ttl = self.ttl;
            self.entries
                .retain(|_, verified_at| now.duration_since(*verified_at) < ttl);
            if self.entries.len() >= self.max_entries {
                // Still full of live answers: drop one arbitrary entry
                // rather than grow without bound; its owner re-verifies.
                if let Some(victim) = self.entries.keys().next().cloned() {
                    self.entries.remove(&victim);
                }
            }
        }
        self.entries.insert(key, now);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PrivateLookupError {
    #[error("private lookup verifier is not configured")]
    NotConfigured,
    #[error("login required")]
    Unauthorized,
    #[error("bound account required")]
    Forbidden,
    #[error("toolbox private lookup verifier request failed")]
    Upstream,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolboxResponse<T> {
    #[allow(dead_code)]
    status: Option<i64>,
    #[allow(dead_code)]
    message: Option<String>,
    updated_data: Option<T>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolboxUserSettings {
    kratos_identity_id: Option<String>,
    #[serde(default)]
    game_account_bindings: Vec<ToolboxGameAccountBinding>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolboxGameAccountBinding {
    server: String,
    user_id: sonic_rs::Value,
}

impl PrivateLookupVerifier {
    pub fn from_config(config: &ToolboxConfig) -> Option<Self> {
        let Some(base_url) = normalize_base_url(&config.base_url) else {
            tracing::info!("private lookups are off: toolbox.base_url is empty");
            return None;
        };
        // Told apart from "not configured" in the log, never by the value.
        let rejected = |setting: &str| {
            tracing::warn!(
                setting,
                "toolbox credential is not a valid header value; private lookups are disabled"
            );
        };
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        let token = config.binding_check_token.trim();
        let lookup = if token.is_empty() {
            let secret = config.auth_proxy_secret.trim();
            let auth_proxy_secret = (!secret.is_empty())
                .then(|| sensitive_header(secret))
                .transpose()
                .inspect_err(|_| rejected("auth_proxy_secret"))
                .ok()?;
            let authorization = config.authorization.trim();
            if !authorization.is_empty() {
                let value = sensitive_header(authorization)
                    .inspect_err(|_| rejected("authorization"))
                    .ok()?;
                headers.insert(AUTHORIZATION, value);
            }
            Lookup::UserProfile { auth_proxy_secret }
        } else {
            let Some(value) = bearer_header(token) else {
                rejected("binding_check_token");
                return None;
            };
            headers.insert(AUTHORIZATION, value);
            Lookup::BindingCheck
        };
        if let Ok(value) = HeaderValue::from_str(config.user_agent.trim())
            && !value.as_bytes().is_empty()
        {
            headers.insert(USER_AGENT, value);
        }

        let client = reqwest::Client::builder()
            .redirect(authenticated_redirects())
            .timeout(TOOLBOX_TIMEOUT)
            .connect_timeout(TOOLBOX_CONNECT_TIMEOUT)
            .default_headers(headers)
            .build()
            .ok()?;
        log_active_way(&lookup, !config.authorization.trim().is_empty());
        Some(Self {
            base_url,
            lookup,
            client,
            bound: Arc::new(Mutex::new(BoundUserCache::new(
                Duration::from_secs(config.verify_cache_ttl_secs),
                config.verify_cache_max_entries,
            ))),
        })
    }

    pub async fn verify_bound_user(
        &self,
        subject: &str,
        owner: Option<&str>,
        server: SekaiServerRegion,
        user_id: &str,
    ) -> Result<(), PrivateLookupError> {
        let subject = subject.trim();
        if subject.is_empty() {
            return Err(PrivateLookupError::Unauthorized);
        }
        let owner = owner.map(str::trim).filter(|value| !value.is_empty());
        if let Some(owner) = owner
            && owner != subject
        {
            return Err(PrivateLookupError::Forbidden);
        }

        let key: BoundUserKey = (subject.to_owned(), server, user_id.trim().to_owned());
        if self.cached_bound(&key) {
            return Ok(());
        }
        let bound = match &self.lookup {
            Lookup::BindingCheck => self.check_binding(subject, server, user_id.trim()).await?,
            Lookup::UserProfile { auth_proxy_secret } => {
                self.profile_has_binding(auth_proxy_secret.as_ref(), subject, server, user_id)
                    .await?
            }
        };
        if !bound {
            return Err(PrivateLookupError::Forbidden);
        }
        self.bound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, Instant::now());
        Ok(())
    }

    fn cached_bound(&self, key: &BoundUserKey) -> bool {
        self.bound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_bound(key, Instant::now())
    }

    async fn check_binding(
        &self,
        subject: &str,
        server: SekaiServerRegion,
        user_id: &str,
    ) -> Result<bool, PrivateLookupError> {
        if user_id.is_empty() {
            return Ok(false);
        }
        let question = sonic_rs::to_vec(&BindingCheckRequest {
            identity_id: subject,
            server,
            game_user_id: user_id,
        })
        .map_err(|_| PrivateLookupError::Upstream)?;
        let response = self
            .client
            .post(format!("{}{BINDING_CHECK_PATH}", self.base_url))
            .header(CONTENT_TYPE, "application/json")
            .body(question)
            .send()
            .await
            .map_err(toolbox_unreachable)?;
        let status = response.status();
        if status != StatusCode::OK {
            // Any refusal concerns Tracker, not the user: 401 is a token
            // Toolbox does not know, 404 a Toolbox without the check.
            tracing::warn!(
                status = status.as_u16(),
                "Toolbox did not answer the binding check"
            );
            return Err(PrivateLookupError::Upstream);
        }
        let body = response.bytes().await.map_err(toolbox_unreachable)?;
        sonic_rs::from_slice::<BindingCheckResponse>(&body)
            .map(|answer| answer.bound)
            .map_err(|_| {
                tracing::warn!(
                    "Toolbox answered the binding check with neither yes nor no; \
                     check toolbox.base_url"
                );
                PrivateLookupError::Upstream
            })
    }

    async fn profile_has_binding(
        &self,
        auth_proxy_secret: Option<&HeaderValue>,
        subject: &str,
        server: SekaiServerRegion,
        user_id: &str,
    ) -> Result<bool, PrivateLookupError> {
        let url = format!("{}/api/user/me", self.base_url);
        let identity = sensitive_header(subject).map_err(|_| PrivateLookupError::Upstream)?;
        let mut request = self
            .client
            .get(url)
            .header("X-Kratos-Identity-Id", identity);
        if let Some(secret) = auth_proxy_secret {
            request = request.header("X-Auth-Proxy-Secret", secret.clone());
        }
        let response = request.send().await.map_err(toolbox_unreachable)?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            return Err(PrivateLookupError::Unauthorized);
        }
        if !status.is_success() {
            return Err(PrivateLookupError::Upstream);
        }

        let body = response.bytes().await.map_err(toolbox_unreachable)?;
        let response = sonic_rs::from_slice::<ToolboxResponse<ToolboxUserSettings>>(&body)
            .map_err(|_| PrivateLookupError::Upstream)?;
        let Some(settings) = response.updated_data else {
            return Err(PrivateLookupError::Upstream);
        };
        if settings
            .kratos_identity_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|value| !value.is_empty() && value != subject)
        {
            return Ok(false);
        }

        let requested_server = server.to_string();
        let requested_user_id = user_id.trim();
        Ok(settings.game_account_bindings.iter().any(|binding| {
            binding
                .server
                .trim()
                .eq_ignore_ascii_case(&requested_server)
                && normalize_toolbox_user_id(&binding.user_id)
                    .as_deref()
                    .is_some_and(|value| value == requested_user_id)
        }))
    }
}

fn log_active_way(lookup: &Lookup, authorization: bool) {
    match lookup {
        Lookup::BindingCheck => tracing::info!(
            "private lookups use the Toolbox binding check with toolbox.binding_check_token; \
             toolbox.auth_proxy_secret and toolbox.authorization are not used"
        ),
        // Also what a misspelled binding_check_token looks like, because
        // unknown keys are ignored on load.
        Lookup::UserProfile {
            auth_proxy_secret: None,
        } if !authorization => tracing::warn!(
            "private lookups read the Toolbox user profile, but no Toolbox credential is set; \
             set toolbox.binding_check_token to use the binding check"
        ),
        Lookup::UserProfile { auth_proxy_secret } => tracing::info!(
            auth_proxy_secret = auth_proxy_secret.is_some(),
            authorization,
            "private lookups read the Toolbox user profile; \
             set toolbox.binding_check_token to use the binding check"
        ),
    }
}

/// Logs the kind of failure only: the error itself names the address.
fn toolbox_unreachable(err: reqwest::Error) -> PrivateLookupError {
    let reason = if err.is_connect() {
        "connect"
    } else if err.is_timeout() {
        "timeout"
    } else {
        "other"
    };
    tracing::warn!(reason, "no answer from Toolbox for a private lookup");
    PrivateLookupError::Upstream
}

/// `None` also for a token with a space in it, such as a pasted
/// `Bearer <token>`.
fn bearer_header(token: &str) -> Option<HeaderValue> {
    if token.contains(char::is_whitespace) {
        return None;
    }
    sensitive_header(&format!("Bearer {token}")).ok()
}

fn normalize_base_url(value: &str) -> Option<String> {
    let trimmed = value.trim().trim_end_matches('/');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn normalize_toolbox_user_id(value: &sonic_rs::Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| value.as_i64().map(|value| value.to_string()))
        .or_else(|| value.as_u64().map(|value| value.to_string()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::State;
    use axum::http::{HeaderMap, Uri};
    use axum::routing::get;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    #[test]
    fn malformed_credentials_disable_the_verifier() {
        for (authorization, secret) in [("bad\nvalue", ""), ("", "bad\nvalue")] {
            let config = ToolboxConfig {
                base_url: "http://localhost".into(),
                authorization: authorization.into(),
                auth_proxy_secret: secret.into(),
                ..ToolboxConfig::default()
            };
            assert!(PrivateLookupVerifier::from_config(&config).is_none());
        }
        for token in ["bad\nvalue", "Bearer tracker-token"] {
            let config = ToolboxConfig {
                base_url: "http://localhost".into(),
                binding_check_token: token.into(),
                auth_proxy_secret: "shared-secret".into(),
                ..ToolboxConfig::default()
            };
            assert!(PrivateLookupVerifier::from_config(&config).is_none());
        }
        // The binding check does not read the older credentials.
        let config = ToolboxConfig {
            base_url: "http://localhost".into(),
            binding_check_token: "tracker-token".into(),
            auth_proxy_secret: "bad\nvalue".into(),
            authorization: "bad\nvalue".into(),
            ..ToolboxConfig::default()
        };
        assert!(PrivateLookupVerifier::from_config(&config).is_some());
    }

    #[tokio::test]
    async fn binding_check_sends_only_its_own_token() {
        let toolbox = FakeToolbox::answering(StatusCode::OK, r#"{"bound":true}"#).await;
        let verifier = toolbox.verifier();
        for _ in 0..2 {
            verifier
                .verify_bound_user(
                    " identity-1 ",
                    Some("identity-1"),
                    SekaiServerRegion::Jp,
                    " 123456789 ",
                )
                .await
                .expect("bound account should verify");
        }

        let requests = toolbox.requests.lock().await;
        assert_eq!(requests.len(), 1, "a positive answer is reused");
        let (target, headers, body) = &requests[0];
        assert_eq!(target, "POST /internal/event-tracker/binding-check");
        assert_eq!(
            body,
            r#"{"identity_id":"identity-1","server":"jp","game_user_id":"123456789"}"#
        );
        let authorization: Vec<_> = headers.get_all("authorization").iter().collect();
        assert_eq!(authorization, ["Bearer tracker-token"]);
        assert_eq!(headers["content-type"], "application/json");
        assert!(!headers.contains_key("x-auth-proxy-secret"));
        assert!(!headers.contains_key("x-kratos-identity-id"));
    }

    #[tokio::test]
    async fn binding_check_answers_other_than_yes_are_neither_cached_nor_retried() {
        let ok = StatusCode::OK;
        for (status, body, forbidden) in [
            (ok, r#"{"bound":false}"#, true),
            (ok, r#"{"bound":"true"}"#, false),
            (ok, "{}", false),
            (ok, "", false),
            (StatusCode::NO_CONTENT, "", false),
            (StatusCode::BAD_REQUEST, "{}", false),
            // Toolbox refuses Tracker here. The user is logged in.
            (
                StatusCode::UNAUTHORIZED,
                r#"{"error":"unauthorized"}"#,
                false,
            ),
            (StatusCode::NOT_FOUND, r#"{"bound":true}"#, false),
            (StatusCode::SERVICE_UNAVAILABLE, r#"{"bound":true}"#, false),
        ] {
            let toolbox = FakeToolbox::answering(status, body).await;
            let verifier = toolbox.verifier();
            for asked in 1..=2 {
                let err = verifier
                    .verify_bound_user("identity-1", None, SekaiServerRegion::Jp, "123456789")
                    .await
                    .expect_err("only a yes opens the account");
                assert!(
                    if forbidden {
                        matches!(err, PrivateLookupError::Forbidden)
                    } else {
                        matches!(err, PrivateLookupError::Upstream)
                    },
                    "{status} {body}: {err:?}"
                );
                let requests = toolbox.requests.lock().await;
                assert_eq!(requests.len(), asked, "{status} {body}");
                assert!(
                    requests
                        .iter()
                        .all(|(target, ..)| target.starts_with("POST "))
                );
            }
        }
    }

    #[tokio::test]
    async fn binding_check_is_not_asked_without_an_account_or_for_another_owner() {
        let toolbox = FakeToolbox::answering(StatusCode::OK, r#"{"bound":true}"#).await;
        let verifier = toolbox.verifier();
        for (owner, user_id) in [(None, " "), (Some("identity-2"), "123456789")] {
            let err = verifier
                .verify_bound_user("identity-1", owner, SekaiServerRegion::Jp, user_id)
                .await
                .expect_err("nothing to ask");
            assert!(matches!(err, PrivateLookupError::Forbidden));
        }
        assert!(toolbox.requests.lock().await.is_empty());
    }

    #[tokio::test]
    async fn a_toolbox_that_refuses_connections_or_hangs_is_an_upstream_failure() {
        // Keep the HTTP client's TRACE lines out of the global logger another
        // test installs.
        let _quiet = tracing::dispatcher::set_default(&tracing::Dispatch::none());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let toolbox = FakeToolbox {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            requests: Arc::default(),
        };
        let hanging = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            stream.readable().await.unwrap();
            // The question is here. From now on only timers can end the wait.
            tokio::time::pause();
            std::future::pending::<()>().await;
        });
        let verifier = toolbox.verifier();
        let ask = || async {
            tokio::time::timeout(
                TOOLBOX_TIMEOUT * 2,
                verifier.verify_bound_user("identity-1", None, SekaiServerRegion::Jp, "123456789"),
            )
            .await
            .expect("the wait is bounded")
        };
        assert!(matches!(ask().await, Err(PrivateLookupError::Upstream)));

        // Dropping the task closes the port.
        hanging.abort();
        assert!(hanging.await.unwrap_err().is_cancelled());
        assert!(matches!(ask().await, Err(PrivateLookupError::Upstream)));
    }

    #[tokio::test]
    async fn verifies_bound_account_and_forwards_auth_proxy_headers() {
        let headers_seen = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_toolbox(
            r#"{"updatedData":{"kratosIdentityId":"identity-1","gameAccountBindings":[{"server":"jp","userId":123456789}]}}"#,
            headers_seen.clone(),
        )
        .await;
        let verifier = PrivateLookupVerifier::from_config(&ToolboxConfig {
            base_url,
            binding_check_token: " ".to_owned(),
            auth_proxy_secret: "shared-secret".to_owned(),
            user_agent: "verifier-test".to_owned(),
            ..ToolboxConfig::default()
        })
        .expect("verifier");

        verifier
            .verify_bound_user(
                "identity-1",
                Some("identity-1"),
                SekaiServerRegion::Jp,
                "123456789",
            )
            .await
            .expect("bound account should verify");

        let headers = headers_seen.lock().await;
        assert_eq!(headers[0].0, "identity-1");
        assert_eq!(headers[0].1, "shared-secret");
    }

    #[tokio::test]
    async fn rejects_owner_mismatch_before_toolbox_lookup() {
        let headers_seen = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_toolbox(
            r#"{"updatedData":{"kratosIdentityId":"identity-1","gameAccountBindings":[{"server":"jp","userId":123456789}]}}"#,
            headers_seen.clone(),
        )
        .await;
        let verifier = PrivateLookupVerifier::from_config(&ToolboxConfig {
            base_url,
            ..ToolboxConfig::default()
        })
        .expect("verifier");

        let err = verifier
            .verify_bound_user(
                "identity-1",
                Some("identity-2"),
                SekaiServerRegion::Jp,
                "123456789",
            )
            .await
            .expect_err("owner mismatch should reject");

        assert!(matches!(err, PrivateLookupError::Forbidden));
        assert!(headers_seen.lock().await.is_empty());
    }

    #[tokio::test]
    async fn rejects_unbound_account() {
        let headers_seen = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_toolbox(
            r#"{"updatedData":{"kratosIdentityId":"identity-1","gameAccountBindings":[{"server":"en","userId":123456789}]}}"#,
            headers_seen,
        )
        .await;
        let verifier = PrivateLookupVerifier::from_config(&ToolboxConfig {
            base_url,
            ..ToolboxConfig::default()
        })
        .expect("verifier");

        let err = verifier
            .verify_bound_user("identity-1", None, SekaiServerRegion::Jp, "123456789")
            .await
            .expect_err("unbound account should reject");

        assert!(matches!(err, PrivateLookupError::Forbidden));
    }

    #[tokio::test]
    async fn positive_answers_are_cached_per_subject_server_and_uid() {
        let headers_seen = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_toolbox(
            r#"{"updatedData":{"kratosIdentityId":"identity-1","gameAccountBindings":[{"server":"jp","userId":123456789},{"server":"en","userId":5}]}}"#,
            headers_seen.clone(),
        )
        .await;
        let verifier = PrivateLookupVerifier::from_config(&ToolboxConfig {
            base_url,
            ..ToolboxConfig::default()
        })
        .expect("verifier");

        for _ in 0..3 {
            verifier
                .verify_bound_user("identity-1", None, SekaiServerRegion::Jp, "123456789")
                .await
                .expect("bound account should verify");
        }
        assert_eq!(headers_seen.lock().await.len(), 1);

        // Another uid or server of the same subject is its own lookup.
        verifier
            .verify_bound_user("identity-1", None, SekaiServerRegion::En, "5")
            .await
            .expect("bound account should verify");
        assert_eq!(headers_seen.lock().await.len(), 2);

        // The owner check still runs on a cached answer.
        let err = verifier
            .verify_bound_user(
                "identity-1",
                Some("identity-2"),
                SekaiServerRegion::Jp,
                "123456789",
            )
            .await
            .expect_err("owner mismatch should reject");
        assert!(matches!(err, PrivateLookupError::Forbidden));
        assert!(matches!(
            verifier
                .verify_bound_user(" ", None, SekaiServerRegion::Jp, "123456789")
                .await,
            Err(PrivateLookupError::Unauthorized)
        ));
        assert_eq!(headers_seen.lock().await.len(), 2);

        // A rejection is asked again every time; a subject is only cached
        // for the uid it was verified for.
        for _ in 0..2 {
            let err = verifier
                .verify_bound_user("identity-1", None, SekaiServerRegion::Jp, "42")
                .await
                .expect_err("unbound uid should reject");
            assert!(matches!(err, PrivateLookupError::Forbidden));
        }
        assert_eq!(headers_seen.lock().await.len(), 4);
        assert_eq!(headers_seen.lock().await[3].0, "identity-1");
    }

    #[tokio::test]
    async fn a_zero_ttl_disables_the_cache() {
        let headers_seen = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_toolbox(
            r#"{"updatedData":{"kratosIdentityId":"identity-1","gameAccountBindings":[{"server":"jp","userId":123456789}]}}"#,
            headers_seen.clone(),
        )
        .await;
        let verifier = PrivateLookupVerifier::from_config(&ToolboxConfig {
            base_url,
            verify_cache_ttl_secs: 0,
            ..ToolboxConfig::default()
        })
        .expect("verifier");
        for _ in 0..2 {
            verifier
                .verify_bound_user("identity-1", None, SekaiServerRegion::Jp, "123456789")
                .await
                .expect("bound account should verify");
        }
        assert_eq!(headers_seen.lock().await.len(), 2);
    }

    #[test]
    fn bound_user_cache_expires_and_stays_bounded() {
        let key = |uid: &str| ("s".to_owned(), SekaiServerRegion::Jp, uid.to_owned());
        let start = Instant::now();
        let mut cache = BoundUserCache::new(Duration::from_secs(45), 2);
        assert!(!cache.is_bound(&key("1"), start));
        cache.insert(key("1"), start);
        assert!(cache.is_bound(&key("1"), start + Duration::from_secs(44)));
        assert!(!cache.is_bound(&key("1"), start + Duration::from_secs(45)));
        assert!(
            cache.entries.is_empty(),
            "expired entries are dropped on read"
        );

        cache.insert(key("1"), start);
        cache.insert(key("2"), start + Duration::from_secs(10));
        // Full of live answers: something is evicted, nothing grows.
        cache.insert(key("3"), start + Duration::from_secs(20));
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.is_bound(&key("3"), start + Duration::from_secs(20)));
        // Full of expired answers: they are swept instead.
        cache.insert(key("4"), start + Duration::from_secs(70));
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.is_bound(&key("4"), start + Duration::from_secs(70)));
        // Re-verifying a cached key refreshes it without counting twice.
        cache.insert(key("5"), start + Duration::from_secs(70));
        cache.insert(key("5"), start + Duration::from_secs(80));
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.is_bound(&key("5"), start + Duration::from_secs(124)));

        let mut disabled = BoundUserCache::new(Duration::ZERO, 2);
        disabled.insert(key("1"), start);
        assert!(disabled.entries.is_empty());
    }

    /// Method and path, headers, body.
    type SeenRequest = (String, HeaderMap, String);

    /// Gives every request the same answer and remembers what was asked.
    struct FakeToolbox {
        base_url: String,
        requests: Arc<Mutex<Vec<SeenRequest>>>,
    }

    impl FakeToolbox {
        async fn answering(status: StatusCode, answer: &'static str) -> Self {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let app = Router::new()
                .fallback(
                    move |State(requests): State<Arc<Mutex<Vec<SeenRequest>>>>,
                          method: axum::http::Method,
                          uri: Uri,
                          headers: HeaderMap,
                          body: String| async move {
                        let target = format!("{method} {uri}");
                        requests.lock().await.push((target, headers, body));
                        (status, answer)
                    },
                )
                .with_state(requests.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}/", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self { base_url, requests }
        }

        /// Configured with the older credentials as well, as during an update.
        fn verifier(&self) -> PrivateLookupVerifier {
            PrivateLookupVerifier::from_config(&ToolboxConfig {
                base_url: self.base_url.clone(),
                binding_check_token: " tracker-token\n".to_owned(),
                auth_proxy_secret: "shared-secret".to_owned(),
                authorization: "Bearer older-token".to_owned(),
                ..ToolboxConfig::default()
            })
            .expect("verifier")
        }
    }

    pub(crate) async fn spawn_toolbox(
        body: &'static str,
        headers_seen: Arc<Mutex<Vec<(String, String)>>>,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("local addr");
        let app = Router::new().route(
            "/api/user/me",
            get(move |headers: HeaderMap| {
                let headers_seen = headers_seen.clone();
                async move {
                    let identity = headers
                        .get("x-kratos-identity-id")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let secret = headers
                        .get("x-auth-proxy-secret")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    headers_seen.lock().await.push((identity, secret));
                    (
                        axum::http::StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        body,
                    )
                }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test app");
        });
        format!("http://{addr}")
    }
}
