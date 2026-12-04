//! rustdusa-server: the Rust front door that will sit in front of a Medusa v2 backend.
//!
//! Today it only answers `/health`. Ported Store API routes are added one at a time, each one
//! checked against responses recorded from the original Medusa before it is switched on; every
//! route not ported yet will be forwarded to Medusa unchanged.

use axum::{Router, routing::get};

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(9200);
    let app = Router::new().route("/health", get(|| async { "OK" }));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind");
    println!("rustdusa-server listening on 127.0.0.1:{port}");
    axum::serve(listener, app).await.expect("server");
}
