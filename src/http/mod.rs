//! The REST API: routing, middleware and response conventions.
//!
//! Every response is JSON. Successes are `{ "data": ... }` (plus `"meta"` on lists);
//! failures are `{ "error": { "code", "message", "details"?, "requestId" } }`.
//! Every response carries `X-Request-Id`.

pub mod handlers;
pub mod ratelimit;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::engine::Store;
use crate::error::ApiError;
use ratelimit::RateLimiter;

pub struct Inner {
    pub store: Result<Store, String>,
    pub limiter: RateLimiter,
}

/// Shared state of the router.
#[derive(Clone)]
pub struct AppState(pub Arc<Inner>);

impl AppState {
    pub fn new(store: Store) -> Self {
        Self(Arc::new(Inner {
            store: Ok(store),
            limiter: RateLimiter::new(),
        }))
    }

    /// A state that answers every request with `server_misconfigured`, so a deployment
    /// with missing environment variables fails loudly and safely instead of crashing.
    pub fn misconfigured(message: String) -> Self {
        Self(Arc::new(Inner {
            store: Err(message),
            limiter: RateLimiter::new(),
        }))
    }

    pub fn store(&self) -> Result<&Store, ApiError> {
        self.0
            .store
            .as_ref()
            .map_err(|msg| ApiError::config(format!("Server configuration is incomplete: {msg}")))
    }
}

// ----- per-request context -------------------------------------------------------------------

pub struct RequestCtx {
    pub id: String,
    pub rate: Mutex<Option<(u32, u32)>>,
}

tokio::task_local! {
    pub static REQUEST: Arc<RequestCtx>;
}

pub fn request_id() -> String {
    REQUEST.try_with(|r| r.id.clone()).unwrap_or_default()
}

fn set_rate_headers(limit: u32, remaining: u32) {
    let _ = REQUEST.try_with(|r| *r.rate.lock().unwrap() = Some((limit, remaining)));
}

// ----- responses ---------------------------------------------------------------------------

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body =
            json!({ "code": self.code, "message": self.message, "requestId": request_id() });
        if let Some(d) = self.details {
            body["details"] = d;
        }
        let mut resp = (self.status, axum::Json(json!({ "error": body }))).into_response();
        if let Some(secs) = self.retry_after {
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(secs));
        }
        resp
    }
}

pub fn data(status: StatusCode, value: Value) -> Response {
    (status, axum::Json(json!({ "data": value }))).into_response()
}

pub fn data_with_meta(value: Value, meta: Value) -> Response {
    (
        StatusCode::OK,
        axum::Json(json!({ "data": value, "meta": meta })),
    )
        .into_response()
}

// ----- router ------------------------------------------------------------------------------

pub fn router(state: AppState) -> Router {
    use handlers as h;
    let max_body = state
        .store()
        .map(|s| s.config().limits.max_body_bytes)
        .unwrap_or(1024 * 1024);
    Router::new()
        .route("/", get(h::root))
        .route("/v1", get(h::root))
        .route("/v1/health", get(h::health))
        .route("/v1/admin/status", get(h::admin_status))
        .route("/v1/admin/apps", get(h::list_apps).post(h::create_app))
        .route(
            "/v1/admin/apps/{app}",
            get(h::admin_get_app)
                .patch(h::update_app)
                .delete(h::delete_app),
        )
        .route("/v1/{app}", get(h::get_app))
        .route("/v1/{app}/_keys", get(h::list_keys).post(h::create_key))
        .route(
            "/v1/{app}/_keys/{key_id}",
            axum::routing::delete(h::revoke_key),
        )
        .route("/v1/{app}/_batch", post(h::batch))
        .route("/v1/{app}/_collections", get(h::list_collections))
        .route(
            "/v1/{app}/_collections/{collection}",
            get(h::get_collection)
                .put(h::put_collection)
                .delete(h::delete_collection),
        )
        .route(
            "/v1/{app}/{collection}",
            get(h::list_records).post(h::create_record),
        )
        .route(
            "/v1/{app}/{collection}/{id}",
            get(h::get_record)
                .put(h::put_record)
                .patch(h::patch_record)
                .delete(h::delete_record),
        )
        .route(
            "/v1/{app}/{collection}/{id}/_history",
            get(h::record_history),
        )
        .fallback(h::not_found)
        .method_not_allowed_fallback(h::method_not_allowed)
        .layer(DefaultBodyLimit::max(max_body))
        .layer(middleware::from_fn_with_state(state.clone(), envelope))
        .with_state(state)
}

const EXPOSED_HEADERS: &str =
    "ETag, Location, Retry-After, X-Request-Id, X-RateLimit-Limit, X-RateLimit-Remaining";

/// Outermost middleware: request id, CORS, security headers, access log.
async fn envelope(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let started = Instant::now();
    let ctx = Arc::new(RequestCtx {
        id: crate::ids::request_id(),
        rate: Mutex::new(None),
    });
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let cors_origins: &[String] = match &state.0.store {
        Ok(s) => &s.config().cors_origins,
        Err(_) => &[],
    };
    let allowed_origin = origin.filter(|o| cors_origins.iter().any(|a| a == "*" || a == o));

    let mut resp = if method == Method::OPTIONS && allowed_origin.is_some() {
        let mut r = StatusCode::NO_CONTENT.into_response();
        let h = r.headers_mut();
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(
                "Authorization, Content-Type, If-Match, If-None-Match, X-API-Key",
            ),
        );
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
        r
    } else {
        REQUEST.scope(ctx.clone(), next.run(req)).await
    };

    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&ctx.id) {
        h.insert(HeaderName::from_static("x-request-id"), v);
    }
    if let Some((limit, remaining)) = *ctx.rate.lock().unwrap() {
        h.insert(
            HeaderName::from_static("x-ratelimit-limit"),
            HeaderValue::from(limit),
        );
        h.insert(
            HeaderName::from_static("x-ratelimit-remaining"),
            HeaderValue::from(remaining),
        );
    }
    if let Some(o) = &allowed_origin {
        if let Ok(v) = HeaderValue::from_str(o) {
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
        }
        h.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(EXPOSED_HEADERS),
        );
        h.append(header::VARY, HeaderValue::from_static("Origin"));
    }
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }

    eprintln!(
        "{}",
        json!({
            "level": if resp.status().is_server_error() { "error" } else { "info" },
            "event": "request",
            "requestId": ctx.id,
            "method": method.as_str(),
            "path": path,
            "status": resp.status().as_u16(),
            "ms": started.elapsed().as_millis() as u64,
        })
    );
    resp
}

// ----- request helpers ---------------------------------------------------------------------

/// The presented credential: `Authorization: Bearer <token>` or `X-API-Key: <token>`.
pub fn bearer(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let v = v.trim();
        if let Some(t) = v
            .strip_prefix("Bearer ")
            .or_else(|| v.strip_prefix("bearer "))
        {
            return Some(t.trim().to_string());
        }
    }
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_string())
}

/// Best-effort client address (Vercel sets `x-real-ip` and `x-forwarded-for`).
pub fn client_ip(headers: &HeaderMap) -> String {
    headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(',').next())
        })
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}

/// Report a rate budget in the response headers; a disabled limit (0) reports nothing.
pub(crate) fn record_rate(limit: u32, remaining: u32) {
    if limit > 0 {
        set_rate_headers(limit, remaining);
    }
}
