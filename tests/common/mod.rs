//! Shared helpers: a full router over the in-memory backend, and a tiny client.
#![allow(dead_code)]

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use std::sync::Arc;
use tower::ServiceExt;

use cairn::backend::Backend;
use cairn::backend::memory::MemoryBackend;
use cairn::config::Config;

pub struct TestApp {
    pub router: Router,
    pub backend: Arc<MemoryBackend>,
    pub admin: String,
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: axum::http::HeaderMap,
    pub body: Value,
}

impl Resp {
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }
    pub fn code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or("")
    }
}

impl TestApp {
    pub fn new() -> Self {
        Self::with_config(Config::for_tests())
    }

    pub fn with_config(cfg: Config) -> Self {
        let backend = Arc::new(MemoryBackend::new());
        Self::with_backend(cfg, backend.clone(), backend)
    }

    /// A router over `backend` (typically a wrapper around `memory`), keeping
    /// `memory` at hand for assertions, fault injection and call counting.
    pub fn with_backend(
        cfg: Config,
        memory: Arc<MemoryBackend>,
        backend: Arc<dyn Backend>,
    ) -> Self {
        let admin = cfg.admin_token.clone();
        let router = cairn::app_with_backend(backend, cfg);
        Self {
            router,
            backend: memory,
            admin,
        }
    }

    pub async fn req(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Resp {
        send(&self.router, method, uri, token, body, headers).await
    }

    pub async fn get(&self, uri: &str, token: &str) -> Resp {
        self.req("GET", uri, Some(token), None, &[]).await
    }
    pub async fn post(&self, uri: &str, token: &str, body: Value) -> Resp {
        self.req("POST", uri, Some(token), Some(body), &[]).await
    }
    pub async fn put(&self, uri: &str, token: &str, body: Value) -> Resp {
        self.req("PUT", uri, Some(token), Some(body), &[]).await
    }
    pub async fn patch(&self, uri: &str, token: &str, body: Value) -> Resp {
        self.req("PATCH", uri, Some(token), Some(body), &[]).await
    }
    pub async fn delete(&self, uri: &str, token: &str) -> Resp {
        self.req("DELETE", uri, Some(token), None, &[]).await
    }

    /// Create an application and return its full-access key.
    pub async fn create_app(&self, name: &str) -> String {
        let r = self
            .post(
                "/v1/admin/apps",
                &self.admin.clone(),
                serde_json::json!({ "name": name }),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
        r.body["data"]["key"]["secret"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Issue a key with the given permissions (and optional collection scope).
    pub async fn key(&self, app: &str, perms: &[&str], collections: Option<&[&str]>) -> String {
        let mut body = serde_json::json!({ "name": "test", "permissions": perms });
        if let Some(c) = collections {
            body["collections"] = serde_json::json!(c);
        }
        let r = self
            .post(&format!("/v1/{app}/_keys"), &self.admin.clone(), body)
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
        r.body["data"]["secret"].as_str().unwrap().to_string()
    }
}

/// Send one request through `router` and decode the JSON response (any backend).
pub async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> Resp {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    Resp {
        status,
        headers,
        body,
    }
}
