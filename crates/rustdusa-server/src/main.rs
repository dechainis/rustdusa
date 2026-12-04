//! rustdusa-server: a Rust front door in front of an unmodified Medusa v2 backend.
//!
//! Every request goes through [`router`]. A ported route answers a request only when it understands
//! all of it (see each route's `accepts`); anything else, and every route not ported, is forwarded
//! to Medusa unchanged by [`proxy`].
//!
//! Configuration (environment):
//! - `PORT`: where to listen (default 9200)
//! - `MEDUSA_URL`: the Medusa backend everything not ported goes to, e.g. `http://127.0.0.1:9000`
//! - `DATABASE_URL`: Medusa's Postgres, read-only use
//! - `RUSTDUSA_DB_POOL`: Postgres connections (default 10, as Medusa's)
//! - `RUSTDUSA_PORTED=off`: kill switch, forward everything to Medusa

mod medusa_http;
mod proxy;
mod store;

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    response::Response,
    routing::get,
};
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;

pub struct AppState {
    pub db: sqlx::PgPool,
    pub upstream: proxy::Upstream,
    pub ported: bool,
}

pub type Shared = Arc<AppState>;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is required"))
}

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(9200);
    let db = PgPoolOptions::new()
        .max_connections(
            std::env::var("RUSTDUSA_DB_POOL")
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(10),
        )
        .connect_lazy(&env("DATABASE_URL"))
        .expect("DATABASE_URL");
    let state = Arc::new(AppState {
        db,
        upstream: proxy::Upstream::new(&env("MEDUSA_URL")),
        ported: std::env::var("RUSTDUSA_PORTED").as_deref() != Ok("off"),
    });

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind");
    println!("rustdusa-server listening on 127.0.0.1:{port}");
    axum::serve(listener, router(state)).await.expect("server");
}

fn router(state: Shared) -> Router {
    Router::new()
        .route("/store/product-categories", get(store::categories::list))
        .route(
            "/store/product-categories/{id}",
            get(store::categories::retrieve),
        )
        .route("/store/products", get(store::products::list))
        .route("/store/regions", get(store::regions::list))
        .route("/store/regions/{id}", get(store::regions::retrieve))
        .route("/store/currencies", get(store::currencies::list))
        .route("/store/currencies/{code}", get(store::currencies::retrieve))
        .route("/store/collections", get(store::collections::list))
        .route("/store/collections/{id}", get(store::collections::retrieve))
        .fallback(forward)
        .with_state(state)
}

async fn forward(State(state): State<Shared>, req: Request<Body>) -> Response {
    state.upstream.forward(req).await
}
