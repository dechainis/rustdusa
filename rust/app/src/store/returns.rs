//! `POST /store/returns`, as Medusa 2.23 answers it (`@medusajs/medusa/dist/api/store/returns`,
//! `createAndCompleteReturnOrderWorkflow` in `@medusajs/core-flows`). Notes:
//! `rust/research/returns.md`.
//!
//! The route runs the workflow and answers `{ return }`, the order module's freshly created
//! `Return` entity as MikroORM serializes it (with the order it loaded, its items and their
//! details). The workflow reads the order, validates the request, reads the return shipping
//! option, then writes in three modules: a return fulfillment (fulfillment module), the return,
//! its items, its shipping method and a confirmed order change that bumps the order's version
//! and recomputes its summary (order module), and the `return_fulfillment` link; then
//! `order.return_requested`. A refusal after the first write leaves rows behind (Medusa does not
//! undo the shipping method, nor the order change of a failed `receive_now`).
//!
//! Ported here: only the refusals that come before any write, which read and write nothing:
//! - the middlewares' (`super::store_depth::return_prelude`): no publishable key, the zod
//!   errors of the body (`StorePostReturnsReqSchema`) and of the query (`ReturnsParams`);
//! - `404 Order id not found: <id>` (`useRemoteQueryStep` with `throw_if_key_not_found`);
//! - `400 Items with ids <ids> does not exist in order with id <order>.` (the request's item ids,
//!   without repeats, that are not line items of the order's current version);
//! - `400 Return reason with id <ids> does not exists.` and
//!   `400 Cannot apply return reason with id <id> to order with id <order>. Return reason has
//!   nested reasons.` (`validateReturnReasons`).
//!
//! Everything else goes to Medusa: a request that passes those checks (the return itself, and
//! the refusals that come after a write: items not fulfilled, an unknown shipping option, a
//! missing stock location), a canceled or draft order, item ids this port cannot place for sure
//! (in an earlier version of the order only), reasons it cannot judge (an item without a
//! `reason_id` beside one with it, deleted children), a body or query the validator does not
//! judge here.

use super::answerable;
use crate::{Shared, auth_routes, medusa_http};
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create return",
        |state, parts, body| async move {
            // Medusa's middlewares first: the publishable key, the body's and the query's zod
            // schemas (`super::store_depth`). The query (`ReturnsParams`) does not change what
            // the checks below answer.
            if let Err(answer) = super::store_depth::return_prelude(&state, &parts, &body).await {
                return Ok(answer);
            }
            if !auth_routes::is_json(&parts.headers) || !answerable(&state, &parts.headers).await {
                return Ok(None);
            }
            let Some(request) = parse(&body) else {
                return Ok(None);
            };
            refusal(&state.db, &request).await
        },
    )
    .await
}

/// What the checks before the first write look at.
#[derive(Debug, PartialEq)]
struct ReturnRequest {
    order_id: String,
    /// Each item's id and `reason_id` (`None` when absent or null).
    items: Vec<(String, Option<String>)>,
}

fn keys_within(m: &Map<String, Value>, allowed: &[&str]) -> bool {
    m.keys().all(|k| allowed.contains(&k.as_str()))
}

fn optional(m: &Map<String, Value>, key: &str, check: impl Fn(&Value) -> bool) -> bool {
    m.get(key).is_none_or(check)
}

fn nullish_string(v: &Value) -> bool {
    v.is_null() || v.is_string()
}

/// `StorePostReturnsReqSchema`, for bodies this port is sure it accepts: the known keys only.
fn parse(body: &[u8]) -> Option<ReturnRequest> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let m = value.as_object()?;
    let shipping = m.get("return_shipping")?.as_object()?;
    let valid = keys_within(
        m,
        &[
            "order_id",
            "items",
            "return_shipping",
            "note",
            "receive_now",
            "location_id",
        ],
    ) && keys_within(shipping, &["option_id", "price"])
        && shipping.get("option_id").is_some_and(Value::is_string)
        && optional(shipping, "price", Value::is_number)
        && optional(m, "note", nullish_string)
        && optional(m, "receive_now", Value::is_boolean)
        && optional(m, "location_id", nullish_string);
    let order_id = m.get("order_id")?.as_str()?;
    if !valid || order_id.is_empty() {
        return None;
    }
    let mut items = Vec::new();
    for item in m.get("items")?.as_array()? {
        let item = item.as_object()?;
        let ok = keys_within(item, &["id", "quantity", "reason_id", "note"])
            && item
                .get("quantity")
                .and_then(Value::as_f64)
                .is_some_and(|q| q >= 1.0)
            && optional(item, "reason_id", nullish_string)
            && optional(item, "note", nullish_string);
        if !ok {
            return None;
        }
        let reason = item
            .get("reason_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        items.push((item.get("id")?.as_str()?.to_owned(), reason));
    }
    Some(ReturnRequest {
        order_id: order_id.to_owned(),
        items,
    })
}

fn invalid(message: String) -> Option<Response> {
    Some(medusa_http::json(
        StatusCode::BAD_REQUEST,
        &json!({ "type": "invalid_data", "message": message }),
    ))
}

/// `[...new Set(a)].filter(x => !b.has(x))`.
fn difference<'a>(a: impl Iterator<Item = &'a str>, b: &HashSet<String>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    a.filter(|x| seen.insert(*x) && !b.contains(*x)).collect()
}

/// The answer Medusa gives before writing anything, or `None` when the request gets that far.
async fn refusal(
    db: &sqlx::PgPool,
    request: &ReturnRequest,
) -> Result<Option<Response>, sqlx::Error> {
    // The workflow's first step: the order (not deleted).
    let order: Option<(String, i32, bool)> = sqlx::query_as(
        "select status::text, version, is_draft_order from \"order\" \
         where id = $1 and deleted_at is null",
    )
    .bind(&request.order_id)
    .fetch_optional(db)
    .await?;
    let Some((status, version, draft)) = order else {
        return Ok(Some(medusa_http::not_found(format!(
            "Order id not found: {}",
            request.order_id
        ))));
    };
    // `throwIfOrderIsCancelled` (and draft orders, not checked) are left to Medusa.
    if status == "canceled" || draft {
        return Ok(None);
    }

    // `throwIfItemsDoesNotExistsInOrder`: the order's items are the line items of its current
    // version. An id found only in another version (or on a deleted row) is not judged here.
    let rows: Vec<(String, bool)> = sqlx::query_as(
        "select oi.item_id, \
                oi.version = $2 and oi.deleted_at is null \
                  and exists (select 1 from order_line_item li \
                              where li.id = oi.item_id and li.deleted_at is null) \
         from order_item oi where oi.order_id = $1",
    )
    .bind(&request.order_id)
    .bind(version)
    .fetch_all(db)
    .await?;
    let current: HashSet<String> = rows
        .iter()
        .filter(|(_, live)| *live)
        .map(|(id, _)| id.clone())
        .collect();
    let anywhere: HashSet<String> = rows.into_iter().map(|(id, _)| id).collect();
    let ids = || request.items.iter().map(|(id, _)| id.as_str());
    if ids().any(|id| anywhere.contains(id) && !current.contains(id)) {
        return Ok(None);
    }
    let missing = difference(ids(), &current);
    if !missing.is_empty() {
        return Ok(invalid(format!(
            "Items with ids {} does not exist in order with id {}.",
            missing.join(", "),
            request.order_id
        )));
    }

    reasons(db, request).await
}

/// `validateReturnReasons`.
async fn reasons(
    db: &sqlx::PgPool,
    request: &ReturnRequest,
) -> Result<Option<Response>, sqlx::Error> {
    let given: Vec<&str> = request
        .items
        .iter()
        .filter_map(|(_, r)| r.as_deref())
        .filter(|r| !r.is_empty())
        .collect();
    if given.is_empty() {
        // No reason to check: the workflow goes on to write.
        return Ok(None);
    }
    // The reasons are read with every item's `reason_id`, nulls included, as the filter: only a
    // request where each item names one is judged here.
    if given.len() != request.items.len() {
        return Ok(None);
    }
    // Each reason found (not deleted), with its live and deleted children.
    let found: Vec<(String, i64, i64)> = sqlx::query_as(
        "select r.id, \
                (select count(*) from return_reason c \
                  where c.parent_return_reason_id = r.id and c.deleted_at is null), \
                (select count(*) from return_reason c \
                  where c.parent_return_reason_id = r.id and c.deleted_at is not null) \
         from return_reason r where r.id = any($1) and r.deleted_at is null",
    )
    .bind(&given)
    .fetch_all(db)
    .await?;
    if found.iter().any(|(_, _, deleted)| *deleted > 0) {
        return Ok(None);
    }
    let ids: HashSet<String> = found.iter().map(|(id, _, _)| id.clone()).collect();
    let missing = difference(given.iter().copied(), &ids);
    if !missing.is_empty() {
        return Ok(invalid(format!(
            "Return reason with id {} does not exists.",
            missing.join(", ")
        )));
    }
    // Reasons with children, in the order the query returns them (no order): only one is
    // written here.
    let nested: Vec<&str> = found
        .iter()
        .filter(|(_, children, _)| *children > 0)
        .map(|(id, _, _)| id.as_str())
        .collect();
    match nested.as_slice() {
        [] => Ok(None),
        [one] => Ok(invalid(format!(
            "Cannot apply return reason with id {one} to order with id {}. Return reason has \
             nested reasons.",
            request.order_id
        ))),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies() {
        let ok = parse(
            br#"{"order_id":"order_1","items":[{"id":"a","quantity":1,"reason_id":null,"note":"n"}],
                "return_shipping":{"option_id":"so_1","price":0},"note":null,"receive_now":false,
                "location_id":"sloc_1"}"#,
        )
        .unwrap();
        assert_eq!(ok.order_id, "order_1");
        assert_eq!(ok.items, vec![("a".to_owned(), None)]);
        for body in [
            r#"{"order_id":"","items":[],"return_shipping":{"option_id":"s"}}"#,
            r#"{"order_id":"o","items":[],"return_shipping":{}}"#,
            r#"{"order_id":"o","items":[{"id":"a","quantity":0}],"return_shipping":{"option_id":"s"}}"#,
            r#"{"order_id":"o","items":[{"id":"a","quantity":1,"x":1}],"return_shipping":{"option_id":"s"}}"#,
            r#"{"order_id":"o","items":[],"return_shipping":{"option_id":"s"},"refund_amount":1}"#,
            r#"{"order_id":"o","items":{},"return_shipping":{"option_id":"s"}}"#,
        ] {
            assert!(parse(body.as_bytes()).is_none(), "{body}");
        }
    }

    #[test]
    fn difference_keeps_first_order_without_repeats() {
        let b: HashSet<String> = ["b".to_owned()].into();
        assert_eq!(difference(["x", "b", "y", "x"].into_iter(), &b), ["x", "y"]);
    }
}
