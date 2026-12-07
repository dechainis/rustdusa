//! `POST /admin/price-lists`, `POST` and `DELETE /admin/price-lists/:id`:
//! `createPriceListsWorkflow`, `updatePriceListsWorkflow` and `deletePriceListsWorkflow`
//! (`@medusajs/core-flows/price-list`) on the pricing module's `createPriceLists`,
//! `updatePriceLists` and `softDeletePriceLists`.
//!
//! - Create: the price list (status `draft` and type `sale` unless given) and one
//!   `price_list_rule` per rule (`{ attribute, value: [...] }`, `rules_count` their number; no
//!   `rules`, no rule rows and `rules_count` 0). Events: the module's `pricing.price-list.created`
//!   and `pricing.price-list-rule.created`, then the workflow's `price-list.created` with
//!   `{ id }`. The answer is `fetchPriceList` with the request's `fields`
//!   (`transformPriceList`), by the reader of `GET /admin/price-lists/:id`.
//! - Update: `upsertWithReplace` writes the columns the body names and `updated_at` whether they
//!   change or not (a native update: the row is always written), then the workflow's
//!   `price-list.updated` alone (the native update reports no row, so no module event).
//! - Delete: the list soft-deleted with its rules and prices (the model cascades to both),
//!   whether the id exists or not; `price-list.deleted` with `{ id }`; the answer is
//!   `{ id, object: "price_list", deleted: true }`.
//!
//! Left to Medusa: prices (each needs its variant's price set through the product module's
//! link), rules on an update (the rule rows are replaced), `metadata` on an update (merged with
//! `mergeMetadata`), rules with more than one attribute (their rows share a millisecond), a list
//! whose prices exist on delete, dates not written as `toISOString` writes them, unknown keys (the
//! schema strips them: left to Medusa all the same), and every error.

use super::{Published, metadata, now, nullable_date, object_body, text, writable};
use crate::admin_catalog::price_lists::{RETRIEVE_CONFIG, checked, price_lists};
use crate::{Shared, auth_routes, fields::Node, store::reply};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create price list",
        |state, parts, body| async move { create_list(&state, &parts, &body).await },
    )
    .await
}

/// `/admin/price-lists/:id`: the read in [`crate::admin_catalog`], the update and the deletion
/// here, every other method forwarded.
pub async fn price_list(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return crate::admin_catalog::price_lists::retrieve(State(state), Path(id), req).await;
    }
    if method == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "update price list",
            |state, parts, body| async move { update_list(&state, &parts, &body, &id).await },
        )
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(
            state,
            req,
            "delete price list",
            |state, parts, body| async move { delete_list(&state, &parts, &body, &id).await },
        )
        .await;
    }
    state.upstream.forward(req).await
}

/// The fields of the answer, when the query holds only `fields` the reader was checked on.
fn answer_node(parts: &Parts) -> Option<Node> {
    let mut q = crate::store::plain_query(parts.uri.query())?;
    let node = crate::store::take_fields(&mut q, RETRIEVE_CONFIG);
    (q.is_empty() && checked(&node)).then_some(node)
}

const STATUSES: [&str; 2] = ["active", "draft"];
const TYPES: [&str; 2] = ["sale", "override"];

/// The columns a body sets (`None`: not named).
#[derive(Default)]
struct Columns {
    title: Option<String>,
    description: Option<String>,
    status: Option<&'static str>,
    kind: Option<&'static str>,
    starts_at: Option<Option<chrono::DateTime<chrono::Utc>>>,
    ends_at: Option<Option<chrono::DateTime<chrono::Utc>>>,
}

fn column(cols: &mut Columns, key: &str, v: &Value) -> Option<()> {
    match key {
        "title" => cols.title = Some(text(v)?),
        "description" => cols.description = Some(text(v)?),
        "status" => cols.status = Some(STATUSES.into_iter().find(|s| Some(*s) == v.as_str())?),
        "type" => cols.kind = Some(TYPES.into_iter().find(|s| Some(*s) == v.as_str())?),
        // A null date is left alone (`!!starts_at` is false); an empty string would be written.
        "starts_at" => cols.starts_at = Some(nullable_date(v)?),
        "ends_at" => cols.ends_at = Some(nullable_date(v)?),
        _ => return None,
    }
    Some(())
}

/// `rules`: `{ attribute: [string] }` with at most one attribute.
fn rules(v: &Value) -> Option<Vec<(String, Value)>> {
    let m = v.as_object()?;
    if m.len() > 1 {
        return None;
    }
    m.iter()
        .map(|(attribute, values)| {
            let list = values.as_array()?;
            list.iter()
                .all(|x| x.as_str().is_some_and(|s| !s.contains('\0')))
                .then_some(())?;
            (!attribute.contains('\0')).then(|| (attribute.clone(), values.clone()))
        })
        .collect()
}

async fn create_list(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    let (Some(node), Some(body)) = (answer_node(parts), object_body(&parts.headers, body)) else {
        return Ok(None);
    };
    let mut cols = Columns::default();
    let mut list_rules = None;
    let mut meta: Option<Map<String, Value>> = None;
    for (key, v) in &body {
        let ok = match key.as_str() {
            "rules" => rules(v).map(|r| list_rules = Some(r)),
            "metadata" if v.is_null() => Some(()),
            "metadata" => metadata(v).map(|m| meta = Some(m)),
            k => column(&mut cols, k, v),
        };
        if ok.is_none() {
            return Ok(None);
        }
    }
    let (Some(title), Some(description)) = (cols.title, cols.description) else {
        return Ok(None);
    };
    let id = crate::store::new_id("plist");
    let at = now();
    let rules_count = list_rules.as_ref().map_or(0, |r| r.len() as i32);
    let mut tx = state.db.begin().await?;
    sqlx::query(
        "insert into price_list (id, status, starts_at, ends_at, rules_count, title, description, \
           type, created_at, updated_at, metadata) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9, $10)",
    )
    .bind(&id)
    .bind(cols.status.unwrap_or("draft"))
    .bind(cols.starts_at.flatten())
    .bind(cols.ends_at.flatten())
    .bind(rules_count)
    .bind(&title)
    .bind(&description)
    .bind(cols.kind.unwrap_or("sale"))
    .bind(at)
    .bind(meta.map(Value::Object))
    .execute(&mut *tx)
    .await?;
    let mut published = Published::new();
    published.module(
        "pricing.price-list.created",
        "pricing",
        "price_list",
        "created",
        &id,
    );
    for (attribute, value) in list_rules.unwrap_or_default() {
        let rule_id = crate::store::new_id("prule");
        sqlx::query(
            "insert into price_list_rule (id, price_list_id, created_at, updated_at, value, \
               attribute) values ($1, $2, $3, $3, $4, $5)",
        )
        .bind(&rule_id)
        .bind(&id)
        .bind(at)
        .bind(value)
        .bind(attribute)
        .execute(&mut *tx)
        .await?;
        published.module(
            "pricing.price-list-rule.created",
            "pricing",
            "price_list_rule",
            "created",
            &rule_id,
        );
    }
    tx.commit().await?;
    published.workflow("price-list.created", json!({ "id": id }));
    published.emit(events, "price list created").await;
    answer(state, parts, &id, &node).await
}

/// The list read again with the request's fields (`fetchPriceList`). The write is done: when the
/// reader declines, Medusa's own read of it answers.
async fn answer(
    state: &Shared,
    parts: &Parts,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let read = price_lists(&state.db, &[id.to_owned()], node)
        .await?
        .and_then(|mut lists| lists.pop())
        .and_then(|list| reply(StatusCode::OK, json!({ "price_list": list })));
    Ok(Some(match read {
        Some(res) => res,
        None => super::medusa_read(state, parts, &format!("/admin/price-lists/{id}")).await,
    }))
}

async fn update_list(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if let Some(answer) = super::pricing_depth::price_list_update(state, parts, body, id).await? {
        return Ok(Some(answer));
    }
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    let (Some(node), Some(body)) = (answer_node(parts), object_body(&parts.headers, body)) else {
        return Ok(None);
    };
    let mut cols = Columns::default();
    for (key, v) in &body {
        if column(&mut cols, key, v).is_none() {
            return Ok(None);
        }
    }
    let mut tx = state.db.begin().await?;
    let found: Option<String> = sqlx::query_scalar(
        "select id from price_list where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if found.is_none() {
        return Ok(None);
    }
    // A null date is not normalized and goes to the update as null.
    sqlx::query(
        "update price_list set \
           title = coalesce($2, title), description = coalesce($3, description), \
           status = coalesce($4, status), type = coalesce($5, type), \
           starts_at = case when $6 then $7 else starts_at end, \
           ends_at = case when $8 then $9 else ends_at end, \
           updated_at = $10 where id = $1",
    )
    .bind(id)
    .bind(&cols.title)
    .bind(&cols.description)
    .bind(cols.status)
    .bind(cols.kind)
    .bind(cols.starts_at.is_some())
    .bind(cols.starts_at.flatten())
    .bind(cols.ends_at.is_some())
    .bind(cols.ends_at.flatten())
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    // `upsertWithReplace` reports no updated row (its native update returns none), so the
    // module publishes no `pricing.price-list.updated`.
    let mut published = Published::new();
    published.workflow("price-list.updated", json!({ "id": id }));
    published.emit(events, "price list updated").await;
    answer(state, parts, id, &node).await
}

async fn delete_list(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    if parts.uri.query().is_some() || !body.is_empty() || !crate::store::is_id(id) {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    let has_prices: bool = sqlx::query_scalar(
        "select exists(select 1 from price where price_list_id = $1 and deleted_at is null)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if has_prices {
        return Ok(None);
    }
    let at = now();
    let deleted: Vec<String> = sqlx::query_scalar(
        "update price_list set deleted_at = $2, updated_at = $2 \
         where id = $1 and deleted_at is null returning id",
    )
    .bind(id)
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    let mut published = Published::new();
    if !deleted.is_empty() {
        published.module(
            "pricing.price-list.deleted",
            "pricing",
            "price_list",
            "deleted",
            id,
        );
        let rules: Vec<String> = sqlx::query_scalar(
            "update price_list_rule set deleted_at = $2, updated_at = $2 \
             where price_list_id = $1 and deleted_at is null returning id",
        )
        .bind(id)
        .bind(at)
        .fetch_all(&mut *tx)
        .await?;
        for rule_id in rules {
            published.module(
                "pricing.price-list-rule.deleted",
                "pricing",
                "price_list_rule",
                "deleted",
                &rule_id,
            );
        }
    }
    tx.commit().await?;
    published.workflow("price-list.deleted", json!({ "id": id }));
    published.emit(events, "price list deleted").await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "price_list", "deleted": true }),
    ))
}
