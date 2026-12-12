//! The one error type every layer returns, and its mapping to HTTP.
//!
//! Every error a client sees has the same shape:
//!
//! ```json
//! { "error": { "code": "record_not_found", "message": "...", "details": ..., "requestId": "..." } }
//! ```
//!
//! `code` is stable and machine-readable; `message` is for humans and may change.
//! Upstream (GitHub) failures are logged server-side with full detail and reach the
//! client only as a generic `upstream_*` code: tokens, URLs and raw GitHub responses
//! never leave the server.

use axum::http::StatusCode;
use serde_json::Value;
use std::time::Duration;

use crate::backend::BackendError;

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub details: Option<Value>,
    /// Seconds the client should wait before retrying (sent as `Retry-After`).
    pub retry_after: Option<u64>,
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
            retry_after: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn with_retry_after(mut self, secs: u64) -> Self {
        self.retry_after = Some(secs.max(1));
        self
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    pub fn invalid_name(what: &str, value: &str, rule: &str) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            format!("Invalid {what} '{}': {rule}", truncate(value, 80)),
        )
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    pub fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    pub fn precondition_failed(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::PRECONDITION_FAILED,
            "precondition_failed",
            message,
        )
    }

    pub fn validation(details: Value) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            "The record does not match the collection schema",
        )
        .with_details(details)
    }

    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
    }

    pub fn rate_limited(retry_after: Duration) -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many requests; slow down and retry later",
        )
        .with_retry_after(retry_after.as_secs_f64().ceil() as u64)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_misconfigured",
            message,
        )
    }

    pub fn write_contention() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "write_contention",
            "Too many concurrent writes to this application; retry shortly",
        )
        .with_retry_after(1)
    }
}

impl From<BackendError> for ApiError {
    fn from(err: BackendError) -> Self {
        match err {
            BackendError::NotFound(_) => Self::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "The requested resource does not exist",
            ),
            BackendError::AlreadyExists(_) => {
                Self::conflict("already_exists", "The resource already exists")
            }
            // A conflict that escapes the retry loop means contention never settled.
            BackendError::Conflict => Self::write_contention(),
            BackendError::RateLimited { retry_after } => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "upstream_rate_limited",
                "The storage backend's rate limit was reached; retry later",
            )
            .with_retry_after(retry_after.map(|d| d.as_secs()).unwrap_or(60)),
            BackendError::Auth(msg) => {
                log_upstream("auth", &msg);
                Self::new(
                    StatusCode::BAD_GATEWAY,
                    "upstream_auth_failed",
                    "The server could not authenticate with its storage backend",
                )
            }
            BackendError::TooLarge(msg) => {
                log_upstream("too_large", &msg);
                Self::payload_too_large("The request is too large for the storage backend")
            }
            BackendError::DirectoryTooLarge(msg) => {
                log_upstream("directory_too_large", &msg);
                Self::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "collection_too_large",
                    "This collection holds more records than the storage backend can list (100,000)",
                )
            }
            BackendError::Invalid(msg) => {
                log_upstream("invalid", &msg);
                Self::new(
                    StatusCode::BAD_GATEWAY,
                    "upstream_error",
                    "The storage backend rejected the request",
                )
            }
            BackendError::Unavailable(msg) => {
                log_upstream("unavailable", &msg);
                Self::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "upstream_unavailable",
                    "The storage backend is temporarily unavailable; retry shortly",
                )
                .with_retry_after(2)
            }
            BackendError::Corrupt(msg) => {
                log_upstream("corrupt", &msg);
                Self::internal("A stored document could not be read")
            }
        }
    }
}

fn log_upstream(kind: &str, msg: &str) {
    eprintln!(
        "{}",
        serde_json::json!({ "level": "error", "event": "upstream_error", "kind": kind, "detail": msg })
    );
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}
