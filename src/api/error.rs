//! Handler-level error type. Maps to one of three Go responses:
//! 400 (bad path/server), 404 (no row), 500 (db error). Body is always
//! `{"error": "..."}` to match the fiber JSON shape.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use sea_orm::DbErr;
use serde::Serialize;

use crate::api::json::Json;
use crate::api::stats::{API_STATS, incr};

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("invalid server: {0}")]
    InvalidServer(String),
    #[error("not found")]
    NotFound,
    #[error("invalid path parameter: {0}")]
    BadRequest(String),
    #[error("login required")]
    Unauthorized,
    #[error("permission denied")]
    Forbidden,
    #[error("service unavailable: {0}")]
    ServiceUnavailable(String),
    #[error("database: {0}")]
    Db(#[from] DbErr),
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let ApiError::Db(err) = &self {
            tracing::error!(%err, "db error in handler");
        }
        if matches!(self, ApiError::ServiceUnavailable(_)) {
            incr(&API_STATS.service_unavailable);
        }
        let status = match &self {
            ApiError::InvalidServer(_) | ApiError::BadRequest(_) => StatusCode::BAD_REQUEST,
            ApiError::Unauthorized => StatusCode::UNAUTHORIZED,
            ApiError::Forbidden => StatusCode::FORBIDDEN,
            ApiError::NotFound => StatusCode::NOT_FOUND,
            ApiError::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            ApiError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let body = Json(ErrorBody {
            error: match self {
                ApiError::Db(_) => "database error".into(),
                other => other.to_string(),
            },
        });
        (status, body).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_error_variant_to_its_http_status() {
        let cases = [
            (
                ApiError::InvalidServer("xx".into()),
                StatusCode::BAD_REQUEST,
            ),
            (ApiError::BadRequest("bad".into()), StatusCode::BAD_REQUEST),
            (ApiError::Unauthorized, StatusCode::UNAUTHORIZED),
            (ApiError::Forbidden, StatusCode::FORBIDDEN),
            (ApiError::NotFound, StatusCode::NOT_FOUND),
            (
                ApiError::ServiceUnavailable("busy".into()),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                ApiError::Db(DbErr::Custom("broken".into())),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(error.into_response().status(), expected);
        }
    }
}
