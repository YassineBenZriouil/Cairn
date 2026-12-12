//! Local development server.
//!
//! ```sh
//! cargo run --example dev              # in-memory backend, nothing to configure
//! CAIRN_DEV_GITHUB=1 cargo run --example dev   # real GitHub, reads the CAIRN_* variables
//! ```
//!
//! Listens on 127.0.0.1:3000 (override with PORT).

use std::sync::Arc;

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);
    let app = if std::env::var("CAIRN_DEV_GITHUB").as_deref() == Ok("1") {
        eprintln!("cairn dev: GitHub backend (CAIRN_* environment variables)");
        cairn::app_from_env()
    } else {
        let mut cfg = cairn::config::Config::for_tests();
        if let Ok(t) = std::env::var("CAIRN_ADMIN_TOKEN") {
            cfg.admin_token = t;
        }
        eprintln!("cairn dev: in-memory backend; data is lost on exit");
        eprintln!("cairn dev: admin token = {}", cfg.admin_token);
        cairn::app_with_backend(Arc::new(cairn::backend::memory::MemoryBackend::new()), cfg)
    };
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind");
    eprintln!("cairn dev: http://127.0.0.1:{port}/v1/health");
    axum::serve(listener, app).await.expect("serve");
}
