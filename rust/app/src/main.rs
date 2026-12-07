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
//! - `JWT_SECRET`: Medusa's `http.jwtSecret`, to recognize logged-in customers
//! - `REDIS_URL`: Medusa's Redis, where the events of the writes served here are published
//! - `RUSTDUSA_DB_POOL`: Postgres connections (default 10, as Medusa's)
//! - `RUSTDUSA_PORTED=off`: kill switch, forward everything to Medusa
//! - `RUSTDUSA_AUTH=off`: forward every `/auth` route to Medusa (the rest stays ported)
//! - `COOKIE_SECRET`: Medusa's `http.cookieSecret`, to sign and read session cookies
//! - `RUSTDUSA_WORKER=on`: also consume Medusa's event bus queue (see [`worker`]); off by default
//! - `RUSTDUSA_LOCKING=redis`: Medusa locks carts with `@medusajs/locking-redis`; the cart writes
//!   served here take the same locks (see [`locking`]; also `RUSTDUSA_LOCKING_REDIS_URL`,
//!   `RUSTDUSA_LOCKING_PREFIX`); `RUSTDUSA_LOCKING=postgres`: with `@medusajs/locking-postgres`
//!   (its `locking` table; `RUSTDUSA_LOCKING_DATABASE_URL`, default `DATABASE_URL`)
//! - `RUSTDUSA_MEDUSA_CONFIG`: the JSON file `reference/src/scripts/dump-config.ts` writes from the
//!   store's medusa-config (feature flags, plugins, search indexes; see [`config`]). Without it the
//!   answers built from Medusa's configuration go to Medusa
//! - `RUSTDUSA_STORE_SEARCH=off`: forward `POST /store/search`, for a store that exposes search
//!   indexes (see [`store::search`])

mod admin;
mod admin_catalog;
mod admin_customers;
mod admin_inventory;
mod admin_pricing;
mod auth;
mod auth_answers;
mod auth_mfa;
mod auth_mfa_key;
mod auth_reset;
mod auth_routes;
mod auth_session;
mod auth_verification;
mod config;
mod background;
mod decimal;
mod events;
mod fields;
mod graph;
mod inventory_depth;
mod locking;
mod medusa_http;
mod model;
mod order_changes;
mod order_totals;
mod order_transfers;
mod proxy;
mod query_filters;
mod rbac;
mod store;
mod taxes;
mod totals;
mod validation;
mod worker;

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    response::Response,
};
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;

pub struct AppState {
    pub db: sqlx::PgPool,
    pub upstream: proxy::Upstream,
    pub ported: bool,
    /// `JWT_SECRET`, the secret Medusa signs its tokens with. Without it, routes that need a
    /// logged-in actor are forwarded.
    pub jwt_secret: Option<String>,
    /// Medusa's event bus (`REDIS_URL`). Without it, routes that write are forwarded.
    pub events: Option<events::Events>,
    /// Medusa's locking provider (`RUSTDUSA_LOCKING`), for the cart writes.
    pub locking: locking::Locking,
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
        jwt_secret: std::env::var("JWT_SECRET").ok().filter(|s| !s.is_empty()),
        events: std::env::var("REDIS_URL")
            .ok()
            .filter(|url| !url.is_empty())
            .and_then(|url| events::Events::new(&url).ok()),
        locking: locking::Locking::from_env(),
    });
    if std::env::var("RUSTDUSA_LOCKING").is_err()
        && let Some(url) = std::env::var("REDIS_URL").ok().filter(|u| !u.is_empty())
    {
        tokio::spawn(locking::warn_if_shared(url));
    }
    if std::env::var("RUSTDUSA_LOCKING").is_err() {
        tokio::spawn(locking::warn_if_postgres(state.db.clone()));
    }

    if worker::enabled() {
        match std::env::var("REDIS_URL")
            .ok()
            .filter(|url| !url.is_empty())
        {
            Some(url) => {
                worker::spawn(&url, state.db.clone()).expect("RUSTDUSA_WORKER: REDIS_URL")
            }
            None => eprintln!("RUSTDUSA_WORKER=on needs REDIS_URL: the worker is not started"),
        }
    }

    // The admin routes forward until the RBAC check ran (see `admin::rbac_absent`).
    tokio::spawn(admin::warm(state.db.clone()));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind");
    println!("rustdusa-server listening on 127.0.0.1:{port}");
    axum::serve(listener, router(state)).await.expect("server");
}

fn router(state: Shared) -> Router {
    Router::new()
        // auth: Medusa's `/auth/:actor_type/:auth_provider` routes. The handlers answer
        // `emailpass` with any actor type and the other providers' refusals
        // (`auth_routes::actor_and_provider`). Every route under `/auth/{x}/` names its
        // first parameter `actor_type`; in `/auth/{actor_type}/user` it is Medusa's
        // `:auth_provider` (a static last segment wins, as in Medusa's router).
        // ported: GET, POST
        .route(
            "/auth/{actor_type}/{auth_provider}",
            axum::routing::any(auth_routes::actor_provider),
        )
        .route(
            "/auth/{actor_type}/{auth_provider}/register",
            write("POST", auth_routes::register_route),
        )
        .route(
            "/auth/{actor_type}/{auth_provider}/reset-password",
            write("POST", auth_reset::reset_route),
        )
        .route(
            "/auth/{actor_type}/{auth_provider}/update",
            write("POST", auth_reset::update_route),
        )
        // ported: GET, POST
        .route(
            "/auth/{actor_type}/{auth_provider}/callback",
            axum::routing::any(auth_routes::callback),
        )
        .route("/auth/{actor_type}/providers", read(auth_routes::providers))
        .route(
            "/auth/{actor_type}/user",
            write("POST", auth_routes::create_user),
        )
        .route(
            "/auth/verification/request",
            write("POST", auth_verification::request),
        )
        .route(
            "/auth/verification/confirm",
            write("POST", auth_verification::confirm),
        )
        .route(
            "/auth/mfa/factors",
            read_write(
                auth_verification::mfa_factors,
                "POST",
                auth_mfa::create_factor,
            ),
        )
        // auth mfa and cloud auth
        .route(
            "/auth/mfa/factors/{id}/verify",
            write("POST", auth_mfa::verify_factor),
        )
        .route(
            "/auth/mfa/factors/{id}",
            write("DELETE", auth_mfa::disable_factor),
        )
        .route(
            "/auth/mfa/challenges/{id}/verify",
            write("POST", auth_mfa::verify_challenge),
        )
        .route(
            "/auth/mfa/recovery-codes",
            write("POST", auth_mfa::recovery_codes),
        )
        .route("/cloud/auth", read(auth_mfa::cloud_auth))
        .route("/cloud/auth/users", write("POST", auth_mfa::cloud_users))
        .route("/admin/orders", read(admin::orders::list))
        // ported: GET, POST
        .route(
            "/admin/orders/{id}",
            read_write(
                admin::order_edit_confirm::retrieve,
                "POST",
                admin::order_edit_confirm::update,
            ),
        )
        .route(
            "/admin/orders/{id}/preview",
            read(admin::order_edit_confirm::order_preview),
        )
        .route("/admin/orders/{id}/changes", read(admin::orders::changes))
        .route(
            "/admin/users/me",
            read_write(admin::users::me, "POST", admin::user_writes::update_me),
        )
        .route(
            "/admin/users/{id}/auth-providers",
            read(admin::user_writes::auth_providers),
        )
        .route(
            "/admin/users/{id}/reset-password",
            write("POST", admin::user_writes::reset_password),
        )
        .route(
            "/admin/users",
            read(admin::list_route(&admin::users::USERS)),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/users/{id}",
            axum::routing::any(admin::users_writes::user),
        )
        // ported: GET, POST
        .route(
            "/admin/invites",
            axum::routing::any(admin::users_writes::invites),
        )
        .route(
            "/admin/invites/accept",
            write("POST", admin::users_writes::accept),
        )
        // ported: GET, DELETE
        .route(
            "/admin/invites/{id}",
            axum::routing::any(admin::users_writes::invite),
        )
        .route(
            "/admin/invites/{id}/resend",
            write("POST", admin::users_writes::resend),
        )
        .route(
            "/admin/stores",
            read(admin::list_route(&admin::stores::STORES)),
        )
        .route(
            "/admin/stores/{id}",
            read_write(
                admin::retrieve_route(&admin::stores::STORES),
                "POST",
                admin::settings_writes::update_store,
            ),
        )
        .route(
            "/admin/regions",
            read_write(
                admin::list_route(&admin::regions::REGIONS),
                "POST",
                admin::region_writes::create,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/regions/{id}",
            axum::routing::any(admin::region_writes::region),
        )
        .route(
            "/admin/currencies",
            read(admin::list_route(&admin::currencies::CURRENCIES)),
        )
        .route(
            "/admin/currencies/{code}",
            read(admin::retrieve_route(&admin::currencies::CURRENCIES)),
        )
        .route(
            "/admin/sales-channels",
            read_write(
                admin::list_route(&admin::sales_channels::SALES_CHANNELS),
                "POST",
                admin::settings_writes::create_sales_channel,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/sales-channels/{id}",
            axum::routing::any(admin::settings_writes::sales_channel),
        )
        .route(
            "/admin/sales-channels/{id}/products",
            write("POST", admin::settings_writes::sales_channel_products),
        )
        .route(
            "/admin/stock-locations",
            read_write(
                admin::list_route(&admin::stock_locations::STOCK_LOCATIONS),
                "POST",
                admin_inventory::locations::create,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/stock-locations/{id}",
            axum::routing::any(admin_inventory::location_writes::location),
        )
        .route(
            "/admin/api-keys",
            read_write(
                admin::list_route(&admin::api_keys::API_KEYS),
                "POST",
                admin::api_key_writes::create,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/api-keys/{id}",
            axum::routing::any(admin::api_key_writes::api_key),
        )
        .route(
            "/admin/api-keys/{id}/revoke",
            write("POST", admin::api_key_writes::revoke),
        )
        .route(
            "/admin/api-keys/{id}/sales-channels",
            write("POST", admin::api_key_writes::sales_channels),
        )
        .route(
            "/admin/tax-regions",
            read_write(
                admin::list_route(&admin::tax_regions::TAX_REGIONS),
                "POST",
                admin::tax_writes::create_region,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/tax-regions/{id}",
            axum::routing::any(admin::tax_writes::region),
        )
        .route(
            "/admin/tax-rates",
            read_write(
                admin_customers::list(&admin::taxes::TAX_RATES),
                "POST",
                admin::tax_writes::create_rate,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/tax-rates/{id}",
            axum::routing::any(admin::tax_writes::rate),
        )
        .route(
            "/admin/tax-rates/{id}/rules",
            write("POST", admin::tax_writes::add_rule),
        )
        .route(
            "/admin/tax-rates/{id}/rules/{rule_id}",
            write("DELETE", admin::tax_writes::delete_rule),
        )
        .route(
            "/admin/tax-providers",
            read(admin_customers::list(&admin::taxes::TAX_PROVIDERS)),
        )
        .route(
            "/admin/price-preferences",
            read_write(
                admin_customers::list(&admin::taxes::PRICE_PREFERENCES),
                "POST",
                admin::tax_writes::create_preference,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/price-preferences/{id}",
            axum::routing::any(admin::tax_writes::preference),
        )
        .route(
            "/admin/shipping-profiles",
            read_write(
                admin::list_route(&admin::shipping_profiles::SHIPPING_PROFILES),
                "POST",
                admin::settings_writes::create_shipping_profile,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/shipping-profiles/{id}",
            axum::routing::any(admin::settings_writes::shipping_profile),
        )
        .route(
            "/admin/shipping-option-types",
            read_write(
                admin::list_route(&admin::settings_writes::SHIPPING_OPTION_TYPES),
                "POST",
                admin::settings_writes::create_shipping_option_type,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/shipping-option-types/{id}",
            axum::routing::any(admin::settings_writes::shipping_option_type),
        )
        .route(
            "/admin/locales",
            read(admin::list_route(&admin::locales::LOCALES)),
        )
        .route("/admin/locales/{code}", read(admin::locales::retrieve))
        .route(
            "/admin/translations",
            read(admin::list_route(&admin::translations::TRANSLATIONS)),
        )
        .route("/admin/payments", read(admin::payments::list))
        .route("/admin/payments/{id}", read(admin::payments::retrieve))
        .route(
            "/admin/workflows-executions",
            read(admin::workflow_executions::list),
        )
        .route(
            "/admin/workflows-executions/{id}",
            read(admin::workflow_executions::by_id),
        )
        .route(
            "/admin/workflows-executions/{workflow_id}/{transaction_id}",
            read(admin::workflow_executions::by_workflow),
        )
        .route("/admin/layouts/configurations", read(admin::layouts::list))
        .route("/auth/token/refresh", write("POST", auth_routes::refresh))
        // ported: POST, DELETE
        .route("/auth/session", axum::routing::any(auth_session::session))
        .route("/store/product-categories", read(store::categories::list))
        .route(
            "/store/product-categories/{id}",
            read(store::categories::retrieve),
        )
        .route("/store/carts", write("POST", store::carts::create))
        .route(
            "/store/carts/{id}",
            read_write(store::carts::retrieve, "POST", store::cart_update::update),
        )
        .route(
            "/store/carts/{id}/customer",
            write("POST", store::cart_actor::transfer),
        )
        .route(
            "/store/carts/{id}/taxes",
            write("POST", store::cart_taxes::calculate),
        )
        .route(
            "/store/carts/{id}/line-items",
            write("POST", store::cart_items::add),
        )
        .route(
            "/store/carts/{id}/shipping-methods",
            write("POST", store::cart_shipping::add),
        )
        .route(
            "/store/carts/{id}/complete",
            write("POST", store::cart_complete::complete),
        )
        // ported: POST, DELETE
        .route(
            "/store/carts/{id}/promotions",
            axum::routing::any(store::cart_promotions::promotions),
        )
        // ported: POST, DELETE
        .route(
            "/store/carts/{id}/line-items/{line_id}",
            axum::routing::any(store::cart_items::line_item),
        )
        .route(
            "/store/customers",
            write("POST", store::customer_writes::create),
        )
        .route(
            "/store/customers/me",
            read_write(
                store::customers::me,
                "POST",
                store::customer_writes::update_me,
            ),
        )
        .route(
            "/store/customers/me/addresses",
            read_write(
                store::customers::addresses,
                "POST",
                store::customer_writes::create_address,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/store/customers/me/addresses/{id}",
            axum::routing::any(store::customer_writes::address),
        )
        .route("/store/orders", read(store::orders::list))
        .route("/store/orders/{id}", read(store::orders::retrieve))
        .route(
            "/store/shipping-options",
            read(store::shipping_options::list),
        )
        .route(
            "/store/payment-providers",
            read(store::payment_providers::list),
        )
        .route(
            "/store/payment-collections",
            write("POST", store::payment_collections::create),
        )
        .route(
            "/store/payment-collections/{id}/payment-sessions",
            write("POST", store::payment_collections::create_session),
        )
        .route(
            "/store/payment-collections/{id}/payment-sessions/{session_id}",
            write("POST", store::payment_session_update::update),
        )
        .route(
            "/store/shipping-options/{id}/calculate",
            write("POST", store::shipping_calculate::calculate),
        )
        .route("/store/returns", write("POST", store::returns::create))
        .route("/store/locales", read(store::locales::list))
        .route("/store/search", write("POST", store::search::search))
        .route("/store/products", read(store::products::list))
        .route("/store/products/{id}", read(store::products::retrieve))
        .route("/store/product-variants", read(store::variants::list))
        .route(
            "/store/product-variants/{id}",
            read(store::variants::retrieve),
        )
        .route(
            "/store/product-tags",
            read(simple_list(&store::simple::PRODUCT_TAGS)),
        )
        .route(
            "/store/product-tags/{id}",
            read(simple_one(&store::simple::PRODUCT_TAGS)),
        )
        .route(
            "/store/product-types",
            read(simple_list(&store::simple::PRODUCT_TYPES)),
        )
        .route(
            "/store/product-types/{id}",
            read(simple_one(&store::simple::PRODUCT_TYPES)),
        )
        .route(
            "/store/product-options",
            read(simple_list(&store::simple::PRODUCT_OPTIONS)),
        )
        .route(
            "/store/product-options/{id}",
            read(simple_one(&store::simple::PRODUCT_OPTIONS)),
        )
        .route("/store/regions", read(store::regions::list))
        .route("/store/regions/{id}", read(store::regions::retrieve))
        .route("/store/currencies", read(store::currencies::list))
        .route(
            "/store/currencies/{code}",
            read(store::currencies::retrieve),
        )
        .route("/store/collections", read(store::collections::list))
        .route(
            "/store/collections/{id}",
            read(store::collections::retrieve),
        )
        .route("/store/return-reasons", read(store::return_reasons::list))
        .route(
            "/store/return-reasons/{id}",
            read(store::return_reasons::retrieve),
        )
        // payments and transfers
        .route(
            "/store/orders/{id}/transfer/request",
            write("POST", order_transfers::store_request),
        )
        .route(
            "/store/orders/{id}/transfer/cancel",
            write("POST", order_transfers::store_cancel),
        )
        .route(
            "/store/orders/{id}/transfer/decline",
            write("POST", order_transfers::store_decline),
        )
        .route(
            "/admin/product-tags",
            read_write(
                admin_list(&admin_catalog::PRODUCT_TAGS),
                "POST",
                catalog_create(&admin_catalog::catalog_writes::PRODUCT_TAGS),
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/product-tags/{id}",
            axum::routing::any(catalog_one(&admin_catalog::catalog_writes::PRODUCT_TAGS)),
        )
        .route(
            "/admin/product-types",
            read_write(
                admin_list(&admin_catalog::PRODUCT_TYPES),
                "POST",
                catalog_create(&admin_catalog::catalog_writes::PRODUCT_TYPES),
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/product-types/{id}",
            axum::routing::any(catalog_one(&admin_catalog::catalog_writes::PRODUCT_TYPES)),
        )
        .route(
            "/admin/collections",
            read_write(
                admin_list(&admin_catalog::COLLECTIONS),
                "POST",
                catalog_create(&admin_catalog::catalog_writes::COLLECTIONS),
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/collections/{id}",
            axum::routing::any(catalog_one(&admin_catalog::catalog_writes::COLLECTIONS)),
        )
        .route(
            "/admin/product-categories",
            read_write(
                admin_catalog::categories::list,
                "POST",
                admin_catalog::category_writes::create,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/product-categories/{id}",
            axum::routing::any(admin_catalog::category_writes::one),
        )
        .route(
            "/admin/inventory-items",
            read_write(
                admin_catalog::inventory::list,
                "POST",
                admin_inventory::items::create,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/inventory-items/{id}",
            axum::routing::any(admin_inventory::items::item),
        )
        .route(
            "/admin/inventory-items/{id}/location-levels",
            read_write(
                admin_inventory::location_writes::levels,
                "POST",
                admin_inventory::levels::create,
            ),
        )
        // ported: POST, DELETE
        .route(
            "/admin/inventory-items/{id}/location-levels/{location_id}",
            axum::routing::any(admin_inventory::levels::level),
        )
        .route(
            "/admin/reservations",
            read_write(
                admin_inventory::reservations::list,
                "POST",
                admin_inventory::reservation_writes::create,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/reservations/{id}",
            axum::routing::any(admin_inventory::reservation_writes::reservation),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/fulfillment-sets/{id}/service-zones/{zone_id}",
            axum::routing::any(admin::fulfillment_set_writes::zone),
        )
        .route(
            "/admin/products",
            read_write(
                admin_catalog::products::list,
                "POST",
                admin_catalog::product_writes::create,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/products/{id}",
            axum::routing::any(admin_catalog::product_writes::product),
        )
        // ported: GET, POST
        .route(
            "/admin/products/{id}/variants",
            axum::routing::any(admin_catalog::variant_writes::variants),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/products/{id}/variants/{variant_id}",
            axum::routing::any(admin_catalog::product_writes::variant),
        )
        .route(
            "/admin/product-variants",
            read(admin_catalog::products::all_variants),
        )
        .route(
            "/admin/price-lists",
            read_write(
                admin_catalog::price_lists::list,
                "POST",
                admin_pricing::price_lists::create,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/price-lists/{id}",
            axum::routing::any(admin_pricing::price_lists::price_list),
        )
        // ported: GET, POST
        .route(
            "/admin/customers",
            axum::routing::any(admin_customers::writes::customers),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/customers/{id}",
            axum::routing::any(admin_customers::writes::customer),
        )
        // ported: GET, POST
        .route(
            "/admin/customers/{id}/addresses",
            axum::routing::any(admin_customers::writes::addresses),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/customers/{id}/addresses/{address_id}",
            axum::routing::any(admin_customers::writes::address),
        )
        .route(
            "/admin/customers/{id}/customer-groups",
            write("POST", admin_customers::writes::customer_groups),
        )
        // ported: GET, POST
        .route(
            "/admin/customer-groups",
            axum::routing::any(admin_customers::writes::groups),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/customer-groups/{id}",
            axum::routing::any(admin_customers::writes::group),
        )
        .route(
            "/admin/customer-groups/{id}/customers",
            write("POST", admin_customers::writes::group_customers),
        )
        .route(
            "/admin/promotions",
            read_write(
                admin_customers::list(&admin_customers::PROMOTIONS),
                "POST",
                admin_pricing::promotions::create,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/promotions/{id}",
            axum::routing::any(admin_pricing::promotions::promotion),
        )
        .route(
            "/admin/promotions/rule-attribute-options/{rule_type}",
            read(admin_pricing::rule_options::attributes),
        )
        .route(
            "/admin/campaigns",
            read_write(
                admin_customers::list(&admin_customers::CAMPAIGNS),
                "POST",
                admin_pricing::campaigns::create,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/campaigns/{id}",
            axum::routing::any(admin_pricing::campaigns::campaign),
        )
        .route(
            "/admin/return-reasons",
            read_write(
                admin_customers::list(&admin_customers::RETURN_REASONS),
                "POST",
                admin::reason_writes::create_return_reason,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/return-reasons/{id}",
            axum::routing::any(admin::reason_writes::return_reason),
        )
        .route(
            "/admin/refund-reasons",
            read_write(
                admin_customers::list(&admin_customers::REFUND_REASONS),
                "POST",
                admin::reason_writes::create_refund_reason,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/refund-reasons/{id}",
            axum::routing::any(admin::reason_writes::refund_reason),
        )
        .route("/admin/notifications", read(admin_customers::notifications))
        .route(
            "/admin/notifications/{id}",
            read(admin_customers::notification),
        )
        .route(
            "/admin/fulfillment-providers",
            read(admin_customers::list(
                &admin_customers::FULFILLMENT_PROVIDERS,
            )),
        )
        .route(
            "/admin/payments/payment-providers",
            read(admin_customers::list(&admin_customers::PAYMENT_PROVIDERS)),
        )
        .route(
            "/admin/shipping-options",
            read_write(
                admin_customers::list(&admin_customers::SHIPPING_OPTIONS),
                "POST",
                admin::shipping_option_writes::create,
            ),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/shipping-options/{id}",
            axum::routing::any(admin::shipping_option_writes::option),
        )
        // stock locations, fulfillment sets, shipping options, reservations (batch 5)
        .route(
            "/admin/stock-locations/{id}/sales-channels",
            write("POST", admin_inventory::location_writes::sales_channels),
        )
        .route(
            "/admin/stock-locations/{id}/fulfillment-providers",
            write("POST", admin_inventory::location_writes::fulfillment_providers),
        )
        .route(
            "/admin/stock-locations/{id}/fulfillment-sets",
            write("POST", admin_inventory::location_writes::fulfillment_sets),
        )
        .route(
            "/admin/fulfillment-sets/{id}",
            write("DELETE", admin::fulfillment_set_writes::delete_set),
        )
        .route(
            "/admin/fulfillment-sets/{id}/service-zones",
            write("POST", admin::fulfillment_set_writes::create_zone),
        )
        .route(
            "/admin/shipping-options/{id}/rules/batch",
            write("POST", admin::shipping_option_writes::rules_batch),
        )
        .route(
            "/admin/fulfillment-providers/{id}/options",
            read(admin::fulfillment_set_writes::provider_options),
        )
        // order edits
        .route(
            "/admin/order-edits",
            write("POST", admin::order_edits::begin),
        )
        .route(
            "/admin/order-edits/{id}",
            write("DELETE", admin::order_edits::cancel),
        )
        .route(
            "/admin/order-edits/{id}/request",
            write("POST", admin::order_edits::request),
        )
        .route(
            "/admin/order-edits/{id}/confirm",
            write("POST", admin::order_edits::confirm),
        )
        .route(
            "/admin/order-edits/{id}/items",
            write("POST", admin::order_edits::add_items),
        )
        // ported: POST, DELETE
        .route(
            "/admin/order-edits/{id}/items/{action_id}",
            axum::routing::any(admin::order_edits::item_action),
        )
        .route(
            "/admin/order-edits/{id}/items/item/{item_id}",
            write("POST", admin::order_edits::update_item),
        )
        .route(
            "/admin/order-changes/{id}",
            write("POST", admin::order_edits::update_change),
        )
        // order lifecycle
        .route(
            "/admin/orders/{id}/line-items",
            read(admin::order_lifecycle::line_items),
        )
        .route(
            "/admin/orders/{id}/archive",
            write("POST", admin::order_lifecycle::archive),
        )
        .route(
            "/admin/orders/{id}/complete",
            write("POST", admin::order_lifecycle::complete),
        )
        // fulfillments
        .route(
            "/admin/orders/{id}/fulfillments",
            write("POST", admin::fulfillments::create_for_order),
        )
        .route(
            "/admin/orders/{id}/fulfillments/{fulfillment_id}/shipments",
            write("POST", admin::fulfillments::create_shipment),
        )
        // payments and transfers
        .route(
            "/admin/payments/{id}/capture",
            write("POST", admin::order_money::capture),
        )
        .route(
            "/admin/payment-collections",
            write("POST", admin::order_money::create_collection),
        )
        .route(
            "/admin/payment-collections/{id}",
            write("DELETE", admin::order_money::delete_collection),
        )
        .route(
            "/admin/payment-collections/{id}/payment-sessions",
            write("POST", admin::order_money::create_session),
        )
        .route(
            "/admin/payment-collections/{id}/mark-as-paid",
            write("POST", admin::order_money::mark_as_paid),
        )
        .route(
            "/admin/orders/{id}/transfer",
            write("POST", order_transfers::admin_request),
        )
        .route(
            "/admin/orders/{id}/transfer/cancel",
            write("POST", order_transfers::admin_cancel),
        )
        // draft orders
        .route("/admin/draft-orders", read(admin::draft_orders::list))
        // ported: GET, POST, DELETE
        .route(
            "/admin/draft-orders/{id}",
            axum::routing::any(admin::draft_orders::draft_order),
        )
        // admin small writes (the reasons' and categories' routes above are theirs too)
        .route(
            "/admin/collections/{id}/products",
            write(
                "POST",
                admin_catalog::catalog_writes::collection_products,
            ),
        )
        .route(
            "/admin/campaigns/{id}/promotions",
            write("POST", admin::campaign_promotions::promotions),
        )
        // admin products and product options (batch 5)
        // ported: GET, POST
        .route(
            "/admin/product-options",
            axum::routing::any(admin_catalog::product_options::options),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/product-options/{id}",
            axum::routing::any(admin_catalog::product_options::option),
        )
        // ported: GET
        .route(
            "/admin/product-options/{id}/values",
            axum::routing::any(admin_catalog::product_options::values),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/product-options/{id}/values/{value_id}",
            axum::routing::any(admin_catalog::product_options::value),
        )
        .route(
            "/admin/products/{id}/options",
            read(admin_catalog::product_options::product_options),
        )
        // ported: POST
        .route(
            "/admin/products/{id}/variants/{variant_id}/inventory-items",
            axum::routing::any(admin_catalog::variant_writes::link_inventory_item),
        )
        // admin returns
        .route(
            "/admin/returns",
            read_write(admin::returns::list, "POST", admin::returns::begin),
        )
        // ported: GET, POST
        .route(
            "/admin/returns/{id}",
            axum::routing::any(admin::returns::one),
        )
        .route(
            "/admin/returns/{id}/cancel",
            write("POST", admin::returns::cancel),
        )
        // ported: POST, DELETE
        .route(
            "/admin/returns/{id}/request",
            axum::routing::any(admin::returns::request),
        )
        .route(
            "/admin/returns/{id}/request-items",
            write("POST", admin::returns::request_items),
        )
        // ported: POST, DELETE
        .route(
            "/admin/returns/{id}/request-items/{action_id}",
            axum::routing::any(admin::returns::item_action),
        )
        // ported: POST, DELETE
        .route(
            "/admin/returns/{id}/receive",
            axum::routing::any(admin::returns::receive),
        )
        .route(
            "/admin/returns/{id}/receive/confirm",
            write("POST", admin::returns::confirm_receive),
        )
        .route(
            "/admin/returns/{id}/receive-items",
            write("POST", admin::returns::receive_items),
        )
        // ported: POST, DELETE
        .route(
            "/admin/returns/{id}/receive-items/{action_id}",
            axum::routing::any(admin::returns::item_action),
        )
        .route(
            "/admin/returns/{id}/dismiss-items",
            write("POST", admin::returns::dismiss_items),
        )
        // ported: POST, DELETE
        .route(
            "/admin/returns/{id}/dismiss-items/{action_id}",
            axum::routing::any(admin::returns::item_action),
        )
        .route(
            "/admin/returns/{id}/shipping-method",
            write("POST", admin::returns::shipping_method),
        )
        // ported: POST, DELETE
        .route(
            "/admin/returns/{id}/shipping-method/{action_id}",
            axum::routing::any(admin::returns::shipping_action),
        )
        // promotion rules, price list prices, small admin reads
        .route(
            "/admin/promotions/{id}/{rule_type}",
            read(admin_pricing::promotion_rules::rules_of_type),
        )
        .route(
            "/admin/promotions/rule-value-options/{rule_type}/{rule_attribute_id}",
            read(admin_pricing::promotion_rules::value_options),
        )
        .route(
            "/admin/promotions/{id}/rules/batch",
            write("POST", admin_pricing::promotion_rules::rules_batch),
        )
        .route(
            "/admin/promotions/{id}/target-rules/batch",
            write("POST", admin_pricing::promotion_rules::target_rules_batch),
        )
        .route(
            "/admin/price-lists/{id}/prices",
            read(admin_pricing::price_list_prices::list),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/layouts/{zone}/configuration",
            axum::routing::any(admin::settings_reads::layout),
        )
        // admin settings reads: views, property labels, index, translation entities
        .route(
            "/admin/views/entities",
            read(admin::settings_reads::view_configurations),
        )
        .route(
            "/admin/views/{entity}/columns",
            read(admin::settings_reads::view_configurations),
        )
        // ported: GET, POST
        .route(
            "/admin/views/{entity}/configurations",
            axum::routing::any(admin::settings_reads::view_configurations_list),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/views/{entity}/configurations/{id}",
            axum::routing::any(admin::settings_reads::view_configurations),
        )
        // ported: GET, POST
        .route(
            "/admin/property-labels",
            axum::routing::any(admin::settings_reads::view_configurations_list),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/property-labels/{id}",
            axum::routing::any(admin::settings_reads::view_configurations),
        )
        .route("/admin/index/details", read(admin::settings_reads::index))
        .route(
            "/admin/index/sync",
            write("POST", admin::settings_reads::index),
        )
        .route(
            "/admin/translations/entities",
            read(admin::settings_reads::translation_entities),
        )
        .route("/admin/audit-logs", read(admin::settings_reads::audit_logs))
        .route(
            "/admin/audit-logs/{id}",
            read(admin::settings_reads::audit_logs),
        )
        // admin claims
        .route(
            "/admin/claims",
            read_write(admin::claims::list, "POST", admin::claims::begin),
        )
        .route("/admin/claims/{id}", read(admin::claims::one))
        .route(
            "/admin/claims/{id}/cancel",
            write("POST", admin::claims::cancel),
        )
        // ported: POST, DELETE
        .route(
            "/admin/claims/{id}/request",
            axum::routing::any(admin::claims::request),
        )
        .route(
            "/admin/claims/{id}/claim-items",
            write("POST", admin::claims::claim_items),
        )
        // ported: POST, DELETE
        .route(
            "/admin/claims/{id}/claim-items/{action_id}",
            axum::routing::any(admin::claims::claim_item_action),
        )
        .route(
            "/admin/claims/{id}/inbound/items",
            write("POST", admin::claims::inbound_items),
        )
        // ported: POST, DELETE
        .route(
            "/admin/claims/{id}/inbound/items/{action_id}",
            axum::routing::any(admin::claims::inbound_item_action),
        )
        .route(
            "/admin/claims/{id}/inbound/shipping-method",
            write("POST", admin::claims::inbound_shipping),
        )
        // ported: POST, DELETE
        .route(
            "/admin/claims/{id}/inbound/shipping-method/{action_id}",
            axum::routing::any(admin::claims::inbound_shipping_action),
        )
        .route(
            "/admin/claims/{id}/outbound/items",
            write("POST", admin::claims::outbound_items),
        )
        // ported: POST, DELETE
        .route(
            "/admin/claims/{id}/outbound/items/{action_id}",
            axum::routing::any(admin::claims::outbound_item_action),
        )
        .route(
            "/admin/claims/{id}/outbound/shipping-method",
            write("POST", admin::claims::outbound_shipping),
        )
        // ported: POST, DELETE
        .route(
            "/admin/claims/{id}/outbound/shipping-method/{action_id}",
            axum::routing::any(admin::claims::outbound_shipping_action),
        )
        // admin workflow executions: async step results (batch 6)
        .route(
            "/admin/workflows-executions/{workflow_id}/steps/success",
            write("POST", admin::workflow_execution_writes::step),
        )
        .route(
            "/admin/workflows-executions/{workflow_id}/steps/failure",
            write("POST", admin::workflow_execution_writes::step),
        )
        // workflow engine routes: run, the transaction's event stream (batch 8)
        .route(
            "/admin/workflows-executions/{workflow_id}/run",
            write("POST", admin::workflow_execution_writes::run),
        )
        .route(
            "/admin/workflows-executions/{workflow_id}/{transaction_id}/subscribe",
            read(admin::workflow_executions::subscribe_transaction),
        )
        // admin exchanges
        .route(
            "/admin/exchanges",
            read_write(admin::exchanges::list, "POST", admin::exchanges::begin),
        )
        .route("/admin/exchanges/{id}", read(admin::exchanges::one))
        .route(
            "/admin/exchanges/{id}/cancel",
            write("POST", admin::exchanges::cancel),
        )
        // ported: POST, DELETE
        .route(
            "/admin/exchanges/{id}/request",
            axum::routing::any(admin::exchanges::request),
        )
        .route(
            "/admin/exchanges/{id}/inbound/items",
            write("POST", admin::exchanges::inbound_items),
        )
        // ported: POST, DELETE
        .route(
            "/admin/exchanges/{id}/inbound/items/{action_id}",
            axum::routing::any(admin::exchanges::inbound_item_action),
        )
        .route(
            "/admin/exchanges/{id}/inbound/shipping-method",
            write("POST", admin::exchanges::inbound_shipping),
        )
        // ported: POST, DELETE
        .route(
            "/admin/exchanges/{id}/inbound/shipping-method/{action_id}",
            axum::routing::any(admin::exchanges::inbound_shipping_action),
        )
        .route(
            "/admin/exchanges/{id}/outbound/items",
            write("POST", admin::exchanges::outbound_items),
        )
        // ported: POST, DELETE
        .route(
            "/admin/exchanges/{id}/outbound/items/{action_id}",
            axum::routing::any(admin::exchanges::outbound_item_action),
        )
        .route(
            "/admin/exchanges/{id}/outbound/shipping-method",
            write("POST", admin::exchanges::outbound_shipping),
        )
        // ported: POST, DELETE
        .route(
            "/admin/exchanges/{id}/outbound/shipping-method/{action_id}",
            axum::routing::any(admin::exchanges::outbound_shipping_action),
        )
        // draft order writes
        .route(
            "/admin/draft-orders/{id}/convert-to-order",
            write("POST", admin::draft_order_writes::convert),
        )
        // ported: POST, DELETE
        .route(
            "/admin/draft-orders/{id}/edit",
            axum::routing::any(admin::draft_order_writes::edit),
        )
        .route(
            "/admin/draft-orders/{id}/edit/confirm",
            write("POST", admin::draft_order_writes::confirm),
        )
        .route(
            "/admin/draft-orders/{id}/edit/request",
            write("POST", admin::draft_order_writes::request),
        )
        .route(
            "/admin/draft-orders/{id}/edit/items",
            write("POST", admin::draft_order_writes::add_items),
        )
        // ported: POST, DELETE
        .route(
            "/admin/draft-orders/{id}/edit/items/{action_id}",
            axum::routing::any(admin::draft_order_writes::item_action),
        )
        .route(
            "/admin/draft-orders/{id}/edit/items/item/{item_id}",
            write("POST", admin::draft_order_writes::update_item),
        )
        // ported: POST, DELETE
        .route(
            "/admin/draft-orders/{id}/edit/promotions",
            axum::routing::any(admin::draft_order_writes::promotions),
        )
        .route(
            "/admin/draft-orders/{id}/edit/shipping-methods",
            write("POST", admin::draft_order_writes::add_shipping_method),
        )
        // ported: POST, DELETE
        .route(
            "/admin/draft-orders/{id}/edit/shipping-methods/{action_id}",
            axum::routing::any(admin::draft_order_writes::shipping_action),
        )
        // ported: POST, DELETE
        .route(
            "/admin/draft-orders/{id}/edit/shipping-methods/method/{method_id}",
            axum::routing::any(admin::draft_order_writes::shipping_method),
        )
        // order rest (batch 6): the order routes left, standalone fulfillments, refunds
        .route(
            "/admin/orders/{id}/cancel",
            write("POST", admin::order_money::cancel_order),
        )
        .route(
            "/admin/orders/{id}/credit-lines",
            write("POST", admin::order_money::credit_lines),
        )
        .route(
            "/admin/orders/{id}/fulfillments/{fulfillment_id}/cancel",
            write("POST", admin::order_rest::cancel_order_fulfillment),
        )
        .route(
            "/admin/orders/{id}/fulfillments/{fulfillment_id}/mark-as-delivered",
            write("POST", admin::order_rest::mark_as_delivered),
        )
        .route(
            "/admin/orders/{id}/payment-sessions/authorize",
            write("POST", admin::order_money::authorize_session),
        )
        .route(
            "/admin/orders/{id}/transfer/guest",
            write("POST", admin::order_rest::transfer_to_guest),
        )
        .route(
            "/admin/orders/{id}/shipping-options",
            read(admin::order_rest::shipping_options),
        )
        .route(
            "/admin/fulfillments",
            write("POST", admin::order_rest::create_fulfillment),
        )
        .route(
            "/admin/fulfillments/{id}/cancel",
            write("POST", admin::order_rest::cancel_fulfillment),
        )
        .route(
            "/admin/fulfillments/{id}/shipment",
            write("POST", admin::order_rest::create_shipment),
        )
        .route(
            "/admin/payments/{id}/refund",
            write("POST", admin::order_money::refund_payment),
        )
        .route(
            "/store/orders/{id}/transfer/accept",
            write("POST", admin::order_rest::accept_transfer),
        )
        .route(
            "/admin/order-edits/{id}/shipping-method",
            write("POST", admin::order_rest::edit_add_shipping_method),
        )
        // ported: POST, DELETE
        .route(
            "/admin/order-edits/{id}/shipping-method/{action_id}",
            axum::routing::any(admin::order_rest::edit_shipping_method_action),
        )
        // admin products: deletes, batches, variant inventory links and images
        .route(
            "/admin/products/batch",
            write("POST", admin_catalog::product_batches::products_batch),
        )
        .route(
            "/admin/products/{id}/variants/batch",
            write("POST", admin_catalog::product_batches::variants_batch),
        )
        .route(
            "/admin/products/{id}/variants/inventory-items/batch",
            write("POST", admin_catalog::product_batches::inventory_items_batch),
        )
        .route(
            "/admin/products/{id}/options/batch",
            write("POST", admin_catalog::product_batches::options_batch),
        )
        // ported: POST, DELETE
        .route(
            "/admin/products/{id}/variants/{variant_id}/inventory-items/{inventory_item_id}",
            axum::routing::any(admin_catalog::product_batches::inventory_item_link),
        )
        .route(
            "/admin/products/{id}/images/{image_id}/variants/batch",
            write("POST", admin_catalog::product_batches::image_variants_batch),
        )
        .route(
            "/admin/products/{id}/variants/{variant_id}/images/batch",
            write("POST", admin_catalog::product_batches::variant_images_batch),
        )
        // catalog small (batch 6)
        .route(
            "/admin/product-categories/{id}/products",
            write("POST", admin_catalog::catalog_small::category_products),
        )
        .route(
            "/admin/promotions/{id}/buy-rules/batch",
            write("POST", admin_pricing::promotion_rules::buy_rules_batch),
        )
        .route(
            "/admin/price-lists/{id}/prices/batch",
            write("POST", admin_pricing::pricing_batches::prices_batch),
        )
        .route(
            "/admin/price-lists/{id}/products",
            write("POST", admin_pricing::pricing_batches::products),
        )
        .route(
            "/admin/inventory-items/{id}/location-levels/batch",
            write("POST", admin_inventory::level_batches::item_batch),
        )
        .route(
            "/admin/inventory-items/location-levels/batch",
            write("POST", admin_inventory::level_batches::batch),
        )
        // rbac: the RBAC routes answer Express's 404 while the RBAC module is not installed
        // ported: GET
        .route("/rbac/me/permissions", axum::routing::any(rbac::route("me/permissions")))
        // ported: GET, POST
        .route("/rbac/policies", axum::routing::any(rbac::route("policies")))
        // ported: GET
        .route(
            "/rbac/policies/assignable",
            axum::routing::any(rbac::route("policies/assignable")),
        )
        // ported: GET, POST, DELETE
        .route("/rbac/policies/{id}", axum::routing::any(rbac::route("policies/one")))
        // ported: GET
        .route(
            "/rbac/policies/{id}/roles",
            axum::routing::any(rbac::route("policies/roles")),
        )
        // ported: GET, POST
        .route("/rbac/roles", axum::routing::any(rbac::route("roles")))
        // ported: GET
        .route(
            "/rbac/roles/assignable",
            axum::routing::any(rbac::route("roles/assignable")),
        )
        // ported: GET, POST, DELETE
        .route("/rbac/roles/{id}", axum::routing::any(rbac::route("roles/one")))
        // ported: GET, POST, DELETE
        .route(
            "/rbac/roles/{id}/policies",
            axum::routing::any(rbac::route("roles/policies")),
        )
        // ported: DELETE
        .route(
            "/rbac/roles/{id}/policies/{policy_id}",
            axum::routing::any(rbac::route("roles/policy")),
        )
        // ported: GET, POST, DELETE
        .route(
            "/rbac/roles/{id}/users",
            axum::routing::any(rbac::route("roles/users")),
        )
        // ported: GET, POST, DELETE
        .route(
            "/rbac/roles/{id}/assignments",
            axum::routing::any(rbac::route("roles/assignments")),
        )
        // ported: GET, POST, DELETE
        .route(
            "/admin/users/{id}/roles",
            axum::routing::any(rbac::route("users/roles")),
        )
        // ported: DELETE
        .route(
            "/admin/users/{id}/roles/{role_id}",
            axum::routing::any(rbac::route("users/role")),
        )
        // files, imports, exports, payment webhook
        .route(
            "/admin/uploads",
            write("POST", admin::files_exports::upload),
        )
        .route(
            "/admin/uploads/presigned-urls",
            write("POST", admin::files_exports::presigned_urls),
        )
        .route(
            "/admin/products/import",
            write("POST", admin::files_exports::product_import),
        )
        .route(
            "/admin/products/imports",
            write("POST", admin::files_exports::product_imports),
        )
        .route(
            "/admin/customers/export",
            write("POST", admin::files_exports::customer_export),
        )
        // exports (batch 8): background workflows; these paths must not reach the
        // `/admin/<entity>/{id}` handlers above.
        .route(
            "/admin/products/export",
            write("POST", admin::exports::products),
        )
        // ported: GET, POST
        .route(
            "/admin/orders/export",
            read_write(admin::orders::retrieve, "POST", admin::exports::orders),
        )
        .route(
            "/admin/inventory-items/export",
            write("POST", admin::exports::inventory_items),
        )
        .route(
            "/hooks/payment/{provider}",
            write("POST", admin::files_exports::payment_hook),
        )
        // configuration (batch 7): answered from Medusa's configuration read by rustdusa
        .route(
            "/admin/feature-flags",
            read(admin::configuration::feature_flags),
        )
        .route("/admin/plugins", read(admin::configuration::plugins))
        .route(
            "/admin/search-indexes",
            read(admin::configuration::search_indexes),
        )
        .route(
            "/admin/search-indexes/{id}",
            write("DELETE", admin::configuration::search_index_delete),
        )
        .route(
            "/admin/translations/settings",
            read(admin::configuration::translation_settings),
        )
        .route(
            "/admin/translations/statistics",
            read(admin::configuration::translation_statistics),
        )
        // configuration (batch 8): search, reindex, translation batches, views active, labels
        .route("/admin/search", read(admin::configuration::search))
        .route(
            "/admin/search-indexes/{id}/reindex",
            write("POST", admin::configuration::search_index_reindex),
        )
        .route(
            "/admin/translations/batch",
            write("POST", admin::translation_writes::translations_batch),
        )
        .route(
            "/admin/translations/settings/batch",
            write("POST", admin::translation_writes::settings_batch),
        )
        // ported: GET, POST
        .route(
            "/admin/views/{entity}/configurations/active",
            axum::routing::any(admin::settings_reads::view_configurations),
        )
        .route(
            "/admin/property-labels/batch",
            write("POST", admin::settings_reads::view_configurations),
        )
        // files and background work
        // ported: GET, DELETE
        .route(
            "/admin/uploads/{id}",
            axum::routing::any(admin::files_exports::upload_file),
        )
        .route(
            "/admin/products/imports/{transaction_id}/confirm",
            write("POST", admin::files_exports::product_imports_confirm),
        )
        .route(
            "/admin/products/import/{transaction_id}/confirm",
            write("POST", admin::files_exports::product_import_confirm),
        )
        .fallback(forward)
        // auth answers: Medusa's `authenticate` refusals, before every route (and the fallback)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_answers::gate,
        ))
        // validation: the 400s of the admin writes' zod schemas, before any handler
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            validation::layer,
        ))
        .with_state(state)
}

type Boxed = std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>;

fn simple_list(
    route: &'static store::simple::Simple,
) -> impl Fn(State<Shared>, Request<Body>) -> Boxed + Clone + Send + Sync + 'static {
    move |State(state), req| Box::pin(store::simple::list(state, req, route))
}

fn simple_one(
    route: &'static store::simple::Simple,
) -> impl Fn(State<Shared>, axum::extract::Path<String>, Request<Body>) -> Boxed
+ Clone
+ Send
+ Sync
+ 'static {
    move |State(state), axum::extract::Path(id), req| {
        Box::pin(store::simple::retrieve(state, id, req, route))
    }
}

fn admin_list(
    route: &'static admin_catalog::Simple,
) -> impl Fn(State<Shared>, Request<Body>) -> Boxed + Clone + Send + Sync + 'static {
    move |State(state), req| Box::pin(admin_catalog::simple_list(state, req, route))
}

fn catalog_create(
    route: &'static admin_catalog::catalog_writes::Writable,
) -> impl Fn(State<Shared>, Request<Body>) -> Boxed + Clone + Send + Sync + 'static {
    move |State(state), req| Box::pin(admin_catalog::catalog_writes::create(state, req, route))
}

fn catalog_one(
    route: &'static admin_catalog::catalog_writes::Writable,
) -> impl Fn(State<Shared>, axum::extract::Path<String>, Request<Body>) -> Boxed
+ Clone
+ Send
+ Sync
+ 'static {
    move |State(state), axum::extract::Path(id), req| {
        Box::pin(admin_catalog::catalog_writes::one(state, id, req, route))
    }
}

/// A ported GET route. Every other method on the same path (a CORS preflight, a HEAD, a write
/// Medusa still serves) is forwarded as it came: nothing is refused and no header is added.
fn read<H, T>(handler: H) -> axum::routing::MethodRouter<Shared>
where
    H: axum::handler::Handler<T, Shared>,
    T: 'static,
{
    axum::routing::any(move |State(state): State<Shared>, req: Request<Body>| {
        let handler = handler.clone();
        async move {
            if req.method() == axum::http::Method::GET {
                handler.call(req, state).await
            } else {
                state.upstream.forward(req).await
            }
        }
    })
}

/// A ported route for one other method (`"POST"`). The rest of the path is forwarded as it came.
fn write<H, T>(method: &'static str, handler: H) -> axum::routing::MethodRouter<Shared>
where
    H: axum::handler::Handler<T, Shared>,
    T: 'static,
{
    axum::routing::any(move |State(state): State<Shared>, req: Request<Body>| {
        let handler = handler.clone();
        async move {
            if req.method().as_str() == method {
                handler.call(req, state).await
            } else {
                state.upstream.forward(req).await
            }
        }
    })
}

/// A ported GET route that also ports one other method (`"POST"`) on the same path. Every other
/// method is forwarded as it came, as with [`read`] and [`write`].
fn read_write<R, TR, W, TW>(
    get: R,
    method: &'static str,
    other: W,
) -> axum::routing::MethodRouter<Shared>
where
    R: axum::handler::Handler<TR, Shared>,
    TR: 'static,
    W: axum::handler::Handler<TW, Shared>,
    TW: 'static,
{
    axum::routing::any(move |State(state): State<Shared>, req: Request<Body>| {
        let (get, other) = (get.clone(), other.clone());
        async move {
            if req.method() == axum::http::Method::GET {
                get.call(req, state).await
            } else if req.method().as_str() == method {
                other.call(req, state).await
            } else {
                state.upstream.forward(req).await
            }
        }
    })
}

async fn forward(State(state): State<Shared>, req: Request<Body>) -> Response {
    state.upstream.forward(req).await
}
