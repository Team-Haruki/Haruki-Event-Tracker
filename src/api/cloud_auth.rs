//! Bearer-token gate for `/api/v2/cloud/*`.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::api::http_cache::{PRIVATE_CACHE_CONTROL, with_cache_control};
use crate::api::json::Json;
use crate::auth::{bearer_token, token_matches};
use crate::config::CloudApiConfig;
use std::sync::Arc;

#[derive(serde::Serialize)]
struct ErrorBody {
    error: &'static str,
}

pub async fn require_cloud_token(
    State(state): State<Arc<CloudApiConfig>>,
    req: Request,
    next: Next,
) -> Response {
    let response = if authorized(&state, req.headers()) {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                error: "cloud api token required",
            }),
        )
            .into_response()
    };
    with_cache_control(response, PRIVATE_CACHE_CONTROL)
}

fn authorized(state: &CloudApiConfig, headers: &HeaderMap) -> bool {
    let tokens = &state.tokens;
    if tokens.is_empty() {
        return state.allow_unauthenticated;
    }
    let presented = bearer_token(headers);
    // Compare against every token so timing does not reveal which slot
    // (if any) matched.
    let mut ok = false;
    if let Some(presented) = presented {
        for token in tokens {
            ok |= token_matches(presented, token);
        }
    }
    ok
}
