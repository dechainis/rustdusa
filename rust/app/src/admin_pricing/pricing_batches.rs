//! `POST /admin/price-lists/:id/prices/batch` and `POST /admin/price-lists/:id/products`, as
//! Medusa 2.23 answers them (`@medusajs/medusa/dist/api/admin/price-lists/[id]/...`,
//! `batchPriceListPricesWorkflow` of `@medusajs/core-flows/price-list` and the pricing module).
//! Notes: `rust/research/catalog-small.md`.
//!
//! The workflow runs three branches in parallel: `createPriceListPricesWorkflow` and
//! `updatePriceListPricesWorkflow` (each first checks that the list is live,
//! `validatePriceListsStep`, else `404 Price lists with id: <id> was not found`, even with nothing
//! to create or update) and `removePriceListPricesWorkflow`, which reads the prices by id (any
//! live price, of this list or not), soft deletes them (`softDeletePrices`: `deleted_at`,
//! `updated_at`, and their price rules by cascade; `pricing.price.deleted`) and publishes
//! `price-list.prices_removed` with `{ id: <list>, price_set_ids }` per list. Empty branches
//! publish nothing.
//!
//! - `prices/batch` answers `{ created, updated, deleted: { ids, object: "price", deleted: true } }`
//!   with `ids` the `delete` list exactly as sent (an id that matches no price is listed too).
//! - `products` takes `remove` (a non-empty list of product ids; empty is the route's 400),
//!   finds the list's live prices of those products' live variants (through
//!   `product_variant_price_set`), deletes them as above, and answers the list read again with
//!   the request's `fields` (`fetchPriceList`), as `GET /admin/price-lists/:id` reads it.
//!
//! Answered here: a body that only deletes (`create` and `update` absent or empty), a live list,
//! and at most one live price to delete, of this list and without price rules; ids that match no
//! live price are fine. Left to Medusa: creating and updating prices (the module's
//! `normalizePrices` merges a new price into an existing one with the same constraints), several
//! prices in one request (their events and the price set ids follow a read with no order), a
//! price of another list or a variant's own price (Medusa deletes it all the same), prices with
//! rules, a list that is not live, any query on `prices/batch` and any key but `fields` on
//! `products` (with the `fields` the list read leaves to Medusa), a cookie or a credential other
//! than an admin bearer token, and every body the validators refuse.

use super::{Published, now, object_body, writable};
use crate::admin_catalog::price_lists::{checked, price_lists};
use crate::store::{is_id, plain_query, reply, take_fields};
use crate::{Shared, auth_routes};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

type Answer = Result<Option<Response>, sqlx::Error>;

const LIST_CONFIG: &str = "admin/price-lists#listPriceListQueryConfig";

pub async fn prices_batch(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(
        state,
        req,
        "price list prices batch",
        |s, p, b| async move { batch(&s, &p, &b, &id).await },
    )
    .await
}

pub async fn products(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(state, req, "price list products", |s, p, b| async move {
        remove_products(&s, &p, &b, &id).await
    })
    .await
}

/// A list of ids (`z.array(z.string())`), as plain ids.
fn ids(v: &Value) -> Option<Vec<String>> {
    v.as_array()?
        .iter()
        .map(|id| id.as_str().filter(|s| is_id(s)).map(str::to_owned))
        .collect()
}

/// The `delete` list of a batch body that creates and updates nothing.
fn deletes(body: &Map<String, Value>) -> Option<Vec<String>> {
    let mut delete = Vec::new();
    for (k, v) in body {
        match k.as_str() {
            "create" | "update" => {
                if !v.as_array()?.is_empty() {
                    return None;
                }
            }
            "delete" => delete = ids(v)?,
            _ => return None,
        }
    }
    Some(delete)
}

/// Whether the price list is live, its row locked for the request.
async fn list_live(tx: &mut sqlx::PgConnection, id: &str) -> Result<bool, sqlx::Error> {
    let found: Option<String> = sqlx::query_scalar(
        "select id from price_list where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(found.is_some())
}

/// `removePriceListPricesWorkflow` on the live prices among `ids`: `Ok(None)` when they are not
/// what this port deletes (another list's, several, with rules); else the published events.
async fn remove_prices(
    tx: &mut sqlx::PgConnection,
    list: &str,
    ids: &[String],
) -> Result<Option<Published>, sqlx::Error> {
    let found: Vec<(String, Option<String>, Option<String>, bool)> = sqlx::query_as(
        "select p.id, p.price_list_id, p.price_set_id, \
           exists(select 1 from price_rule r where r.price_id = p.id and r.deleted_at is null) \
         from price p where p.id = any($1) and p.deleted_at is null for update of p",
    )
    .bind(ids)
    .fetch_all(&mut *tx)
    .await?;
    let mut published = Published::new();
    match found.as_slice() {
        [] => {}
        [(price, Some(owner), Some(set), false)] if owner == list => {
            let at = now();
            sqlx::query("update price set deleted_at = $2, updated_at = $2 where id = $1")
                .bind(price)
                .bind(at)
                .execute(&mut *tx)
                .await?;
            published.module(
                "pricing.price.deleted",
                "pricing",
                "price",
                "deleted",
                price,
            );
            published.workflow(
                "price-list.prices_removed",
                json!({ "id": list, "price_set_ids": [set] }),
            );
        }
        _ => return Ok(None),
    }
    Ok(Some(published))
}

async fn batch(state: &Shared, parts: &Parts, body: &[u8], list: &str) -> Answer {
    if let Some(answer) = super::pricing_depth::prices_batch(state, parts, body, list).await? {
        return Ok(Some(answer));
    }
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    if parts.uri.query().is_some() || !is_id(list) {
        return Ok(None);
    }
    let Some(delete) = object_body(&parts.headers, body).and_then(|b| deletes(&b)) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    if !list_live(&mut tx, list).await? {
        return Ok(None);
    }
    let Some(published) = remove_prices(&mut tx, list, &delete).await? else {
        return Ok(None);
    };
    tx.commit().await?;
    published.emit(events, "price list prices removed").await;
    Ok(reply(
        StatusCode::OK,
        json!({
            "created": [],
            "updated": [],
            "deleted": { "ids": delete, "object": "price", "deleted": true },
        }),
    ))
}

async fn remove_products(state: &Shared, parts: &Parts, body: &[u8], list: &str) -> Answer {
    if let Some(answer) = super::pricing_depth::products(state, parts, body, list).await? {
        return Ok(Some(answer));
    }
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    if !is_id(list) {
        return Ok(None);
    }
    let Some(node) = plain_query(parts.uri.query()).and_then(|mut q| {
        let node = take_fields(&mut q, LIST_CONFIG);
        (q.is_empty() && checked(&node)).then_some(node)
    }) else {
        return Ok(None);
    };
    let Some(remove) = object_body(&parts.headers, body).and_then(|b| match b.len() {
        1 => b.get("remove").and_then(ids),
        _ => None,
    }) else {
        return Ok(None);
    };
    if remove.is_empty() {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    if !list_live(&mut tx, list).await? {
        return Ok(None);
    }
    // `fetchPriceListPriceIdsForProduct`: the price sets of the products' variants, then the
    // list's prices in those sets.
    let prices: Vec<String> = sqlx::query_scalar(
        "select p.id from price p where p.deleted_at is null and p.price_list_id = $1 \
           and p.price_set_id in (select l.price_set_id from product_variant_price_set l \
             join product_variant v on v.id = l.variant_id \
             where v.product_id = any($2) and v.deleted_at is null and l.deleted_at is null)",
    )
    .bind(list)
    .bind(&remove)
    .fetch_all(&mut *tx)
    .await?;
    let Some(published) = remove_prices(&mut tx, list, &prices).await? else {
        return Ok(None);
    };
    // The answer is read in the transaction's snapshot first: a list the reader declines is
    // forwarded before anything is written.
    let Some(read) = price_lists(&state.db, &[list.to_owned()], &node).await? else {
        return Ok(None);
    };
    if read.len() != 1 {
        return Ok(None);
    }
    tx.commit().await?;
    published
        .emit(events, "price list product prices removed")
        .await;
    let answer = price_lists(&state.db, &[list.to_owned()], &node)
        .await?
        .and_then(|mut l| l.pop())
        .and_then(|l| reply(StatusCode::OK, json!({ "price_list": l })));
    Ok(Some(answer.unwrap_or_else(|| {
        crate::medusa_http::json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "code": "unknown_error", "type": "unknown_error",
                 "message": "An unknown error occurred." }),
        )
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_bodies() {
        let d = |v: Value| deletes(v.as_object().unwrap());
        assert_eq!(
            d(json!({"delete": ["price_1"], "create": [], "update": []})),
            Some(vec!["price_1".to_owned()])
        );
        assert_eq!(d(json!({})), Some(vec![]));
        assert!(d(json!({"create": [{"amount": 1}]})).is_none());
        assert!(d(json!({"delete": [1]})).is_none());
        assert!(d(json!({"delete": null})).is_none());
        assert!(d(json!({"x": []})).is_none());
    }
}
