//! `GET /store/orders`, as Medusa 2.23 answers it (`@medusajs/medusa/dist/api/store/orders`),
//! for a logged-in customer who has no order yet.
//!
//! The route runs `getOrdersListWorkflow` over the customer's orders (`customer_id` the token's
//! actor, `is_draft_order` false, not deleted). An order's answer needs the order module's
//! versioned items, its stored summary, `decorateOrderTotals` and the payment and fulfillment
//! statuses the workflow works out: none of that is ported, so a customer with any order is left
//! to Medusa. With none, the answer does not depend on `fields`: an empty page with its `count`,
//! `offset` and `limit` (default 50).
//!
//! Answered for a bearer token of a customer (see [`crate::auth`]) with only `fields`, `limit`
//! and `offset`. Filters (`id`, `status`, `$and`...), `order` and other credentials go to Medusa.
//!
//! `GET /store/orders/:id` (`getOrderDetailWorkflow`) is answered here when the request's fields
//! are only the order's own columns, its stored `summary` and the two computed statuses: see
//! [`retrieve`]. The same reader writes the order of `POST /store/carts/:id/complete`
//! ([`order_fields`], [`order_object`]). Totals, items, addresses and shipping methods need
//! `decorateOrderTotals` and the order module's `formatOrder`, which are not ported: those
//! requests go to Medusa (see `rust/research/complete-cart.md`).

use super::{answerable, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, auth, fields::Node, graph::Graph, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

pub const RETRIEVE_CONFIG: &str = "store/orders#retrieveTransformQueryConfig";

/// The order columns this reader writes, as Medusa answers them: plain values, dates as ISO
/// strings, `metadata` as stored. `version` is not a field a request may ask for (the route
/// drops it), but the detail workflow adds it.
const COLUMNS: [&str; 13] = [
    "id",
    "status",
    "display_id",
    "custom_display_id",
    "currency_code",
    "region_id",
    "email",
    "customer_id",
    "sales_channel_id",
    "metadata",
    "created_at",
    "updated_at",
    "version",
];

/// Allowed fields that are no column: the query leaves them out, and the detail workflow sets
/// them after the read (`getLastPaymentStatus`, `getLastFulfillmentStatus`).
const COMPUTED: [&str; 2] = ["payment_status", "fulfillment_status"];

/// The order's keys for a field tree, in Medusa's order: the fields in list order, without the
/// computed ones. `summary` (a relation the module turns into its stored totals) keeps its
/// place in the list. `None` for anything else (totals, relations, `*`), which goes to Medusa.
pub fn order_fields(node: &Node) -> Option<Vec<String>> {
    if !node.children.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for f in &node.fields {
        if COMPUTED.contains(&f.as_str()) {
            continue;
        }
        if !(COLUMNS.contains(&f.as_str()) || f == "summary") {
            return None;
        }
        if !out.contains(f) {
            out.push(f.clone());
        }
    }
    Some(out)
}

/// The order `id` with the keys `fields` (from [`order_fields`]), as the order module answers
/// them for a plain `query.graph`. `None` when the order is missing, deleted or a draft, or its
/// summary is not the one row this reader has seen.
pub async fn order_object(
    db: &PgPool,
    id: &str,
    fields: &[String],
) -> Result<Option<Map<String, Value>>, sqlx::Error> {
    let row = sqlx::query(
        "select id, status::text as status, display_id, custom_display_id, currency_code, \
           region_id, email, customer_id, sales_channel_id, metadata, created_at, updated_at, \
           version, is_draft_order \
         from \"order\" where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    let Some(row) = row.filter(|r| !r.get::<bool, _>("is_draft_order")) else {
        return Ok(None);
    };
    let version: i32 = row.get("version");
    let mut out = Map::new();
    for f in fields {
        let value = match f.as_str() {
            "display_id" => json!(row.get::<Option<i32>, _>("display_id")),
            "version" => json!(version),
            "metadata" => row
                .get::<Option<sqlx::types::Json<Value>>, _>("metadata")
                .map_or(Value::Null, |j| j.0),
            "created_at" | "updated_at" => Value::String(medusa_http::iso(
                row.get::<chrono::DateTime<chrono::Utc>, _>(f.as_str()),
            )),
            "summary" => {
                // The module reads the summary of the order's version; one row is all this
                // reader has seen.
                let found = sqlx::query_scalar::<_, sqlx::types::Json<Value>>(
                    "select totals from order_summary \
                     where order_id = $1 and version = $2 and deleted_at is null",
                )
                .bind(id)
                .bind(version)
                .fetch_all(db)
                .await?;
                match found.as_slice() {
                    [one] => one.0.clone(),
                    _ => return Ok(None),
                }
            }
            column => json!(row.get::<Option<String>, _>(column)),
        };
        out.insert(f.clone(), value);
    }
    Ok(Some(out))
}

/// `GET /store/orders/:id`: `getOrderDetailWorkflow` adds `id`, `status`, `version`,
/// `payment_collections.*` and `fulfillments.*` to the request's fields, reads the order, then
/// sets `payment_status` and `fulfillment_status`. Answered for an anonymous request (the id is
/// the secret) with only `fields`, when they are what [`order_fields`] takes, the order has no
/// fulfillment, and its payment collections need nothing but [`payment_status`] counts. The
/// default fields carry totals and items: those requests, like an unknown id (404), go to
/// Medusa.
pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let anonymous = !req.headers().contains_key(header::AUTHORIZATION)
        && !req.headers().contains_key(header::COOKIE);
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, RETRIEVE_CONFIG);
        q.is_empty().then_some(node)
    });
    let answer = match node.as_ref().and_then(order_fields) {
        Some(mut fields)
            if anonymous && super::is_id(&id) && answerable(&state, req.headers()).await =>
        {
            for extra in ["id", "status", "version"] {
                if !fields.iter().any(|f| f == extra) {
                    fields.push(extra.to_owned());
                }
            }
            detail(&state.db, &id, &fields).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "order", answer).await
}

async fn detail(db: &PgPool, id: &str, fields: &[String]) -> Result<Option<Response>, sqlx::Error> {
    let Some(mut order) = order_object(db, id, fields).await? else {
        return Ok(None);
    };
    let fulfillments: i64 = sqlx::query_scalar(
        "select count(*) from order_fulfillment where order_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    if fulfillments > 0 {
        return Ok(None);
    }
    let links = sqlx::query_scalar::<_, String>(
        "select l.payment_collection_id from order_payment_collection l \
         join payment_collection p on p.id = l.payment_collection_id and p.deleted_at is null \
         where l.order_id = $1 and l.deleted_at is null",
    )
    .bind(id)
    .fetch_all(db)
    .await?;
    // Several collections come in the order the link rows do (no ORDER BY): left to Medusa.
    if links.len() > 1 {
        return Ok(None);
    }
    let collections = match links.first() {
        None => Vec::new(),
        Some(collection) => {
            let star = Node {
                fields: vec!["*".to_owned()],
                children: Vec::new(),
            };
            match Graph::new(db, "payment")
                .fetch("PaymentCollection", std::slice::from_ref(collection), &star)
                .await?
            {
                Some(found) if found.len() == 1 => found,
                _ => return Ok(None),
            }
        }
    };
    let Some(status) = payment_status(&collections) else {
        return Ok(None);
    };
    order.insert("payment_collections".into(), Value::Array(collections));
    order.insert("fulfillments".into(), Value::Array(Vec::new()));
    order.insert("payment_status".into(), status.into());
    order.insert("fulfillment_status".into(), "not_fulfilled".into());
    Ok(reply(StatusCode::OK, json!({ "order": order })))
}

/// `getLastPaymentStatus` for collections with nothing captured or refunded and an amount
/// above zero: then only the collections' own statuses count. `None` otherwise (the captured
/// and refunded branches compare amounts with the currency's epsilon; left to Medusa).
fn payment_status(collections: &[Value]) -> Option<&'static str> {
    let positive = |v: &Value| v.as_f64().is_some_and(|n| n > 0.0);
    let zero = |v: &Value| v.as_f64() == Some(0.0);
    let mut count = std::collections::HashMap::<&str, usize>::new();
    for c in collections {
        if !(zero(&c["captured_amount"]) && zero(&c["refunded_amount"]) && positive(&c["amount"]))
        {
            return None;
        }
        // A status outside the function's own list (`completed`) counts as `NaN` there.
        let status = c["status"].as_str().filter(|s| {
            [
                "not_paid",
                "awaiting",
                "authorized",
                "partially_authorized",
                "canceled",
                "requires_action",
            ]
            .contains(s)
        })?;
        *count.entry(status).or_default() += 1;
    }
    let of = |s: &str| count.get(s).copied().unwrap_or(0);
    let except_canceled = collections.len() - of("canceled");
    Some(if of("requires_action") > 0 {
        "requires_action"
    } else if of("authorized") > 0 {
        if of("authorized") == except_canceled {
            "authorized"
        } else {
            "partially_authorized"
        }
    } else if of("canceled") > 0 && of("canceled") == collections.len() {
        "canceled"
    } else if of("awaiting") > 0 {
        "awaiting"
    } else {
        "not_paid"
    })
}

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let customer = auth::bearer(req.headers(), state.jwt_secret.as_deref(), "customer");
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, 50)?;
        // Parsed only so that `fields` is a parameter this route takes: with no order to
        // write, the answer has none of them.
        take_fields(&mut q, "store/orders#listTransformQueryConfig");
        q.is_empty().then_some(page)
    });
    let answer =
        match (customer, parsed) {
            (Some(who), Some(page)) if answerable(&state, req.headers()).await => async {
                let count: i64 = sqlx::query_scalar(
                    "select count(*) from \"order\" where deleted_at is null \
                     and is_draft_order = false and customer_id = $1",
                )
                .bind(&who.actor_id)
                .fetch_one(&state.db)
                .await?;
                if count > 0 {
                    return Ok(None);
                }
                Ok(reply(
                    StatusCode::OK,
                    json!({ "orders": [], "count": 0, "offset": page.offset, "limit": page.limit }),
                ))
            }
            .await,
            _ => Ok(None),
        };
    or_forward(&state, req, "orders", answer).await
}
