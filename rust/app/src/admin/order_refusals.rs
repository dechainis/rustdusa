//! The refusals of two admin order writes, answered before anything is written: the checks of
//! `requestOrderTransferWorkflow` (`POST /admin/orders/:id/transfer`) and the order read that
//! opens `createOrderFulfillmentWorkflow` (`POST /admin/orders/:id/fulfillments`). Notes:
//! `rust/research/pricing-depth.md`.
//!
//! Each runs only for a plain admin bearer token on a request Medusa's validators surely pass
//! (the generated zod schemas say `Valid`; the transfer's `version`, which the query schema
//! preprocesses with `parseInt`, is taken when it is plain digits). Anything else goes on to the
//! route's own port, or to Medusa.

use crate::{
    Shared,
    admin_customers::admin_actor,
    medusa_http,
    validation::{self, Object, Outcome, schemas},
};
use axum::{
    http::{header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value};
use sqlx::Row;

type Answer = Result<Option<Response>, sqlx::Error>;

/// A plain admin request with a JSON object body.
fn admin_body(state: &Shared, parts: &Parts, body: &[u8]) -> Option<Map<String, Value>> {
    if parts.headers.contains_key(header::COOKIE) || !crate::auth_routes::is_json(&parts.headers) {
        return None;
    }
    admin_actor(state, &parts.headers)?;
    match serde_json::from_slice(body).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// Whether the body surely passes `schema` and the query `AdminGetOrdersOrderParams`: at most
/// `fields` (any string), once, written plainly; `version` is taken out first by
/// [`without_version`]. (The generated query schema holds `version` as a preprocess, which the
/// validator cannot judge.)
fn passes(parts: &Parts, body: &Map<String, Value>, schema: &'static Object) -> bool {
    if !matches!(validation::check(body, schema), Outcome::Valid) {
        return false;
    }
    match parts.uri.query() {
        None => true,
        Some(q) => {
            let plain = |s: &str| !s.contains(['%', '+', '[', ']', '=', '&', '?', '#']);
            q.strip_prefix("fields=").is_some_and(plain)
        }
    }
}

/// `parts` with a `version=<digits>` pair taken out of its query (`AdminGetOrdersOrderParams`
/// reads it with `parseInt`, a number zod passes), or `None` when the query keeps a `version`
/// written any other way.
fn without_version(parts: &Parts) -> Option<Parts> {
    let Some(q) = parts.uri.query() else {
        return Some(parts.clone());
    };
    let mut kept = Vec::new();
    for pair in q.split('&') {
        match pair.strip_prefix("version=") {
            Some(v) if !v.is_empty() && v.len() <= 9 && v.bytes().all(|b| b.is_ascii_digit()) => {}
            _ if pair.starts_with("version") => return None,
            _ => kept.push(pair),
        }
    }
    let path = parts.uri.path();
    let uri = if kept.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", kept.join("&"))
    };
    let mut out = parts.clone();
    out.uri = uri.parse().ok()?;
    Some(out)
}

async fn order_live(db: &sqlx::PgPool, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from \"order\" where id = $1 and deleted_at is null)",
    )
    .bind(id)
    .fetch_one(db)
    .await
}

fn order_not_found(id: &str) -> Response {
    medusa_http::not_found(format!("Order id not found: {id}"))
}

/// `POST /admin/orders/:id/transfer`: the order read (`404 Order id not found`), the customer
/// read (`404 Customer id not found`), then `requestOrderTransferValidationStep`: a canceled
/// order, a guest customer (`Cannot transfer order: <id> to a guest customer account:
/// <email>`), the order's own customer. Drafts are read like any order.
pub(crate) async fn transfer(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(body) = admin_body(state, parts, body) else {
        return Ok(None);
    };
    let Some(plain) = without_version(parts) else {
        return Ok(None);
    };
    if !passes(&plain, &body, &schemas::ORDER_TRANSFER) {
        return Ok(None);
    }
    let Some(customer_id) = body.get("customer_id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let order = sqlx::query(
        "select status::text as status, customer_id from \"order\" \
         where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?;
    let Some(order) = order else {
        return Ok(Some(order_not_found(id)));
    };
    let customer =
        sqlx::query("select email, has_account from customer where id = $1 and deleted_at is null")
            .bind(customer_id)
            .fetch_optional(&state.db)
            .await?;
    let Some(customer) = customer else {
        return Ok(Some(medusa_http::not_found(format!(
            "Customer id not found: {customer_id}"
        ))));
    };
    if order.get::<String, _>("status") == "canceled" {
        return Ok(Some(validation::invalid(&format!(
            "Order with id {id} has been canceled."
        ))));
    }
    if !customer.get::<bool, _>("has_account") {
        // A template literal writes a missing email as `null`.
        let email = customer
            .get::<Option<String>, _>("email")
            .unwrap_or_else(|| "null".to_owned());
        return Ok(Some(validation::invalid(&format!(
            "Cannot transfer order: {id} to a guest customer account: {email}"
        ))));
    }
    if order.get::<Option<String>, _>("customer_id").as_deref() == Some(customer_id) {
        return Ok(Some(validation::invalid(&format!(
            "Order: {id} already belongs to customer: {customer_id}"
        ))));
    }
    Ok(None)
}

/// `POST /admin/orders/:id/fulfillments`: the workflow's first step reads the order
/// (`throwIfKeyNotFound`): `404 Order id not found` for an order that does not exist or is
/// deleted.
pub(crate) async fn fulfillment(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(body) = admin_body(state, parts, body) else {
        return Ok(None);
    };
    if !passes(parts, &body, &schemas::ORDER_FULFILLMENT) || order_live(&state.db, id).await? {
        return Ok(None);
    }
    Ok(Some(order_not_found(id)))
}
