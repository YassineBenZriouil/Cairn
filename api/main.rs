//! The Vercel function. `vercel.json` rewrites every path here; axum routes it.

use tower::ServiceBuilder;
use vercel_runtime::Error;
use vercel_runtime::axum::VercelLayer;

#[tokio::main]
async fn main() -> Result<(), Error> {
    let app = ServiceBuilder::new()
        .layer(VercelLayer::new())
        .service(cairn::app_from_env());
    vercel_runtime::run(app).await
}
