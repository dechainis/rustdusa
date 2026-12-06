//! The Admin API's draft orders (`@medusajs/medusa/dist/api/admin/draft-orders`): the list, one
//! draft and its deletion. A draft order is an order row with `is_draft_order` and status
//! `draft`; the reads share the order reader of [`crate::store::orders`] (see
//! `rust/research/orders.md` and `rust/research/draft-orders.md`).
//!
//! - `GET /admin/draft-orders`: `getOrdersListWorkflow` filtered `is_draft_order: true`, ordered
//!   by id, `limit` 50 by default (`AdminGetDraftOrdersParams`'s, not the query config's 20). The
//!   default fields keep `*items` (the formatted items with their totals, no variant). Filters,
//!   `q`, `order` go to Medusa.
//! - `GET /admin/draft-orders/:id`: `getOrderDetailWorkflow` filtered `is_draft_order: true`; the
//!   validator takes `fields` only: one other key is answered with its 400, a missing order or
//!   one that is not a draft with the 404.
//! - `DELETE /admin/draft-orders/:id`: `deleteDraftOrdersWorkflow`, answered for a draft (status
//!   `draft`, `is_draft_order`) with items, addresses and its summary only: no shipping method,
//!   change, tax line, adjustment, transaction, credit line, return, claim, exchange or link
//!   (`removeRemoteLinkStep` would detach those). The order module's `deleteOrders` hard deletes
//!   the addresses, then the order (Postgres cascades to its items and summary), then the line
//!   items, publishing `order.order-address.deleted`, `order.order.deleted` and
//!   `order.order-line-item.deleted` for the rows each `DELETE ... RETURNING` gives back. Its
//!   refusals are answered with any query: a missing order (404), one that is not a draft
//!   (Medusa's generic 500: the workflow throws a plain `Error`).
//!
//! Every route answers only the plain bearer token of a user ([`super::admin_user`]). Creating a
//! draft stays Medusa's; the update, the conversion and the edit routes are
//! [`super::draft_order_writes`].

use super::{admin_user, writes};
use crate::{
    Shared,
    auth_routes::with_body,
    store::{
        is_id, or_forward,
        orders::{self, Mode, Shape},
        plain_query, reply, take_fields,
    },
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, request::Parts},
    response::Response,
};
use serde_json::json;

pub const RETRIEVE_CONFIG: &str = "admin/draft-orders#retrieveTransformQueryConfig";
pub const LIST_CONFIG: &str = "admin/draft-orders#listTransformQueryConfig";

/// `GET /admin/draft-orders`.
pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    // Filters and `order` as `crate::query_filters` takes them for this route.
    let parsed = crate::query_filters::parse(req.uri().query()).and_then(|mut q| {
        let spec = crate::query_filters::spec(LIST_CONFIG)?;
        let list =
            crate::query_filters::list_query(&mut q, spec, LIST_CONFIG, ("order", "Order"), 50, 1)?;
        q.is_empty().then_some(list)
    });
    let answer = match parsed {
        Some((page, order, node, filters)) if admin_user(&state, req.headers()).await.is_some() => async {
            let db = &state.db;
            let defaults = orders::defaults(LIST_CONFIG);
            if Shape::of(&node, &defaults).is_none() {
                return Ok(None);
            }
            let Some((ids, count)) = crate::query_filters::page_ids(
                db,
                "order",
                "t.deleted_at is null and t.is_draft_order = true",
                &[],
                &filters,
                order.as_ref(),
                &page,
            )
            .await?
            else {
                return Ok(None);
            };
            let mut rows = Vec::new();
            for id in &ids {
                let Some(shape) = Shape::of(&node, &defaults) else {
                    return Ok(None);
                };
                match orders::read(db, id, shape, Mode::List, true).await? {
                    Some(order) => rows.push(serde_json::Value::Object(order)),
                    None => return Ok(None),
                }
            }
            Ok(reply(
                StatusCode::OK,
                json!({ "draft_orders": rows, "count": count, "offset": page.offset, "limit": page.limit }),
            ))
        }
        .await,
        _ => Ok(None),
    };
    or_forward(&state, req, "admin draft orders", answer).await
}

/// Whether `id` is a live draft order (`is_draft_order`, not deleted).
async fn is_draft(db: &sqlx::PgPool, id: &str) -> Result<bool, sqlx::Error> {
    let draft: Option<bool> = sqlx::query_scalar(
        "select is_draft_order from \"order\" where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(draft == Some(true))
}

/// `GET /admin/draft-orders/:id`.
async fn retrieve(
    state: &Shared,
    id: &str,
    query: Option<&str>,
    headers: &axum::http::HeaderMap,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(mut q) = plain_query(query) else {
        return Ok(None);
    };
    let node = take_fields(&mut q, RETRIEVE_CONFIG);
    if !is_id(id) || admin_user(state, headers).await.is_none() {
        return Ok(None);
    }
    // `createSelectParams()` made strict: one unknown key is its 400 (several would be listed
    // in the query's order, which is not kept here).
    if !q.is_empty() {
        let key = q.keys().next().expect("one key").clone();
        let plain = !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        return Ok((q.len() == 1 && plain).then(|| {
            writes::error(
                400,
                "invalid_data",
                format!("Invalid request: Unrecognized fields: '{key}'"),
            )
        }));
    }
    let Some(shape) = Shape::of(&node, &orders::defaults(RETRIEVE_CONFIG)) else {
        return Ok(None);
    };
    // `getOrderDetailWorkflow` filtered `is_draft_order: true` (`throwIfKeyNotFound`).
    if !is_draft(&state.db, id).await? {
        return Ok(Some(writes::error(
            404,
            "not_found",
            format!("Order id not found: {id}"),
        )));
    }
    Ok(orders::read(&state.db, id, shape, Mode::Detail, true)
        .await?
        .and_then(|order| reply(StatusCode::OK, json!({ "draft_order": order }))))
}

/// The tables whose rows make a deletion one this port has not checked: what the order module
/// would delete or cascade beyond items, addresses and the summary, and the links
/// `removeRemoteLinkStep` would detach.
const BLOCKERS: [&str; 12] = [
    "order_shipping",
    "order_change",
    "order_transaction",
    "order_credit_line",
    "order_claim",
    "order_exchange",
    "return",
    "order_cart",
    "order_payment_collection",
    "order_promotion",
    "order_fulfillment",
    "order_change_action",
];

/// `DELETE /admin/draft-orders/:id`.
async fn delete(
    state: Shared,
    parts: Parts,
    body: bytes::Bytes,
    id: String,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(&id) || !body.is_empty() {
        return Ok(None);
    }
    // The refusals of `deleteDraftOrdersWorkflow` (the route reads no query): the order read by
    // `useQueryGraphStep` (`throwIfKeyNotFound`, 404), then `validate-draft-orders`, whose plain
    // `Error` ("One or more orders are not draft") is Medusa's generic 500.
    if state.events.is_some()
        && !parts.headers.contains_key(axum::http::header::COOKIE)
        && admin_user(&state, &parts.headers).await.is_some()
    {
        let row: Option<(String, bool)> = sqlx::query_as(
            "select status::text, is_draft_order from \"order\" where id = $1 and deleted_at is null",
        )
        .bind(&id)
        .fetch_optional(&state.db)
        .await?;
        match row {
            None => {
                return Ok(Some(writes::error(
                    404,
                    "not_found",
                    format!("Order id not found: {id}"),
                )));
            }
            Some((status, draft)) if status != "draft" || !draft => {
                return Ok(Some(super::drafts::unknown_error()));
            }
            Some(_) => {}
        }
    }
    let Some(events) = writes::delete_prelude(&state, &parts, &body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row: Option<(String, bool, Option<String>, Option<String>)> = sqlx::query_as(
        "select status::text, is_draft_order, shipping_address_id, billing_address_id \
         from \"order\" where id = $1 and deleted_at is null for update",
    )
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    // A missing order is Medusa's 404, an order that is not a draft its error.
    let Some((status, true, shipping, billing)) = row else {
        return Ok(None);
    };
    if status != "draft" {
        return Ok(None);
    }
    let blockers = BLOCKERS
        .iter()
        .map(|t| format!("(select count(*) from \"{t}\" where order_id = $1)"))
        .collect::<Vec<_>>()
        .join(" + ");
    let extra: i64 = sqlx::query_scalar(&format!(
        "select {blockers} \
         + (select count(*) from order_line_item_tax_line t join order_item i on i.item_id = t.item_id \
             where i.order_id = $1) \
         + (select count(*) from order_line_item_adjustment a join order_item i on i.item_id = a.item_id \
             where i.order_id = $1)"
    ))
    .bind(&id)
    .fetch_one(&mut *tx)
    .await?;
    if extra > 0 {
        return Ok(None);
    }
    // `deleteOrders`: the order items (any version) give the line items to delete.
    let line_items: Vec<String> =
        sqlx::query_scalar("select item_id from order_item where order_id = $1 order by id")
            .bind(&id)
            .fetch_all(&mut *tx)
            .await?;
    // Medusa reads the items without an ORDER BY, so with several line items the order of their
    // `order.order-line-item.deleted` events is the table's physical order: left to Medusa.
    if line_items.len() > 1 {
        return Ok(None);
    }
    let shared: i64 = sqlx::query_scalar(
        "select count(*) from order_item where item_id = any($1) and order_id <> $2",
    )
    .bind(&line_items)
    .bind(&id)
    .fetch_one(&mut *tx)
    .await?;
    if shared > 0 {
        return Ok(None);
    }
    let addresses: Vec<String> = [shipping, billing].into_iter().flatten().collect();
    let mut published = writes::Published::new();
    if !addresses.is_empty() {
        let deleted: Vec<String> =
            sqlx::query_scalar("delete from order_address where id = any($1) returning id")
                .bind(&addresses)
                .fetch_all(&mut *tx)
                .await?;
        for a in &deleted {
            published.module(
                "order.order-address.deleted",
                ("order", "order_address", "deleted"),
                a,
            );
        }
    }
    let deleted: Vec<String> =
        sqlx::query_scalar("delete from \"order\" where id = $1 returning id")
            .bind(&id)
            .fetch_all(&mut *tx)
            .await?;
    for o in &deleted {
        published.module("order.order.deleted", ("order", "order", "deleted"), o);
    }
    if !line_items.is_empty() {
        let deleted: Vec<String> =
            sqlx::query_scalar("delete from order_line_item where id = any($1) returning id")
                .bind(&line_items)
                .fetch_all(&mut *tx)
                .await?;
        for l in &deleted {
            published.module(
                "order.order-line-item.deleted",
                ("order", "order_line_item", "deleted"),
                l,
            );
        }
    }
    tx.commit().await?;
    published.publish(events, "draft order deleted").await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "draft-order", "deleted": true }),
    ))
}

/// `/admin/draft-orders/:id`: the read and the deletion here; the update's refusals in
/// [`super::draft_order_writes::update`].
pub async fn draft_order(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    match req.method().as_str() {
        "GET" => {
            let query = req.uri().query().map(str::to_owned);
            let headers = req.headers().clone();
            let answer = retrieve(&state, &id, query.as_deref(), &headers).await;
            or_forward(&state, req, "admin draft order", answer).await
        }
        "DELETE" => {
            with_body(state, req, "admin draft order delete", |s, p, b| {
                delete(s, p, b, id)
            })
            .await
        }
        "POST" => super::draft_order_writes::update(state, id, req).await,
        _ => state.upstream.forward(req).await,
    }
}
