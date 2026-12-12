//! # Cairn
//!
//! A serverless JSON document database that runs as a single Rust function on
//! Vercel and keeps its data in a private GitHub repository.
//!
//! - [`backend`]: the git-shaped storage interface, with GitHub and in-memory implementations
//! - [`engine`]: applications, keys, collections, records and optimistic transactions
//! - [`http`]: the REST API (axum router)
//!
//! [`app_from_env`] builds the production router; tests build one over
//! [`backend::memory::MemoryBackend`] with [`app_with_backend`].

#![allow(clippy::result_large_err)]

pub mod backend;
pub mod config;
pub mod engine;
pub mod error;
pub mod http;
pub mod ids;
pub mod keys;
pub mod names;

use std::sync::Arc;

use backend::Backend;
use config::Config;

/// Build the router from environment variables. Configuration errors do not crash
/// the function: every request then answers `500 server_misconfigured` naming the
/// missing variables (never their values).
pub fn app_from_env() -> axum::Router {
    let state = match config::from_env() {
        Ok(env) => match backend::github::GitHubBackend::new(env.github) {
            Ok(gh) => http::AppState::new(engine::Store::new(Arc::new(gh), Arc::new(env.config))),
            Err(e) => http::AppState::misconfigured(e.to_string()),
        },
        Err(msg) => {
            eprintln!(
                "{}",
                serde_json::json!({ "level": "error", "event": "config_error", "detail": msg })
            );
            http::AppState::misconfigured(msg)
        }
    };
    http::router(state)
}

/// Build the router over any backend (tests, local development).
pub fn app_with_backend(backend: Arc<dyn Backend>, config: Config) -> axum::Router {
    http::router(http::AppState::new(engine::Store::new(
        backend,
        Arc::new(config),
    )))
}
