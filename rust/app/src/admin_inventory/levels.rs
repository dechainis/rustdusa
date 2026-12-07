//! An inventory item's levels at a stock location
//! (`api/admin/inventory-items/[id]/location-levels/...`).
//!
//! - `POST .../location-levels`: `createInventoryLevelsWorkflow`. The location must be live
//!   (`validateInventoryLocationsStep`, else 404); the level is created with `stocked_quantity`
//!   and `incoming_quantity` (default 0) and `reserved_quantity` 0
//!   (`inventory.inventory-level.created`, `inventory-level.created`). Medusa creates a level on a
//!   deleted item too and answers `{}`: forwarded. A level the item already has there is the
//!   unique index's 400 and an item with no row the foreign key's 404, both as `dbErrorMapper`
//!   writes them (the insert is tried and rolled back).
//! - `POST .../location-levels/:location_id`: `updateInventoryLevelsWorkflow` on the item's live
//!   level there (none, whatever the item: `ensureInventoryLevels`' 404 `Item <item> is not
//!   stocked at location <location>`). The quantities that
//!   change are written, raw values and `updated_at` with them
//!   (`inventory.inventory-level.updated`); with no change nothing is written and only
//!   `inventory-level.updated` is published.
//! - `DELETE .../location-levels/:location_id`: the route answers `404 Inventory Level for Item
//!   <item> at Location <location> not found` when there is no live level and refuses one with
//!   reservations (`400 not_allowed`), and `deleteInventoryLevelsWorkflow` one with stock (the
//!   route never passes `force`), whatever the item. Medusa reads the level without its
//!   `incoming_quantity`, so incoming stock does
//!   not stop the deletion. The level is soft deleted (`inventory.inventory-level.deleted`,
//!   `inventory-level.deleted`) and the answer is `{ id: <level>, object: "inventory-level",
//!   deleted: true, parent: <item> }`.
//!
//! Quantities are whole numbers here (Medusa takes decimals; their raw value is left to it), and
//! a level whose stored raw values are not the plain digits of its columns is left to Medusa. The
//! answers are the item read again, which must be live.

use super::{Published, item_answer, object_body, only_keys, prelude, quantity, raw};
use crate::admin_catalog::inventory::{RETRIEVE_CONFIG, checked};
use crate::store::{cart_items::now, is_id, new_id};
use crate::{Shared, auth_routes};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

/// A level to create (`AdminCreateInventoryLocationLevel`) or the quantities of an update
/// (`AdminUpdateInventoryLocationLevel`, no `location_id`).
#[derive(Debug, Default, PartialEq)]
pub(super) struct LevelBody {
    pub location_id: String,
    pub stocked: Option<i64>,
    pub incoming: Option<i64>,
}

pub(super) fn level_body(body: &Map<String, Value>, create: bool) -> Option<LevelBody> {
    let keys: &[&str] = if create {
        &["location_id", "stocked_quantity", "incoming_quantity"]
    } else {
        &["stocked_quantity", "incoming_quantity"]
    };
    if !only_keys(body, keys) {
        return None;
    }
    let location_id = if create {
        let id = body.get("location_id")?.as_str()?;
        if !is_id(id) {
            return None;
        }
        id.to_owned()
    } else {
        String::new()
    };
    let take = |name: &str| match body.get(name) {
        None => Some(None),
        Some(v) => quantity(v).map(Some),
    };
    Some(LevelBody {
        location_id,
        stocked: take("stocked_quantity")?,
        incoming: take("incoming_quantity")?,
    })
}

/// Whether the stock location is live (`remoteQuery` on `stock_location` skips deleted rows).
pub(super) async fn location_live(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from stock_location where id = $1 and deleted_at is null)",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
}

/// Whether the item is live; its row is locked for the request.
async fn item_live(tx: &mut Transaction<'_, Postgres>, id: &str) -> Result<bool, sqlx::Error> {
    let found: Option<String> = sqlx::query_scalar(
        "select id from inventory_item where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(found.is_some())
}

/// Creates the level (`inventoryLevelService_.create`) and returns its id.
pub(super) async fn insert(
    tx: &mut Transaction<'_, Postgres>,
    item: &str,
    level: &LevelBody,
) -> Result<String, sqlx::Error> {
    let id = new_id("ilev");
    let stocked = level.stocked.unwrap_or(0);
    let incoming = level.incoming.unwrap_or(0);
    sqlx::query(
        "insert into inventory_level (id, created_at, updated_at, inventory_item_id, location_id, \
           stocked_quantity, reserved_quantity, incoming_quantity, raw_stocked_quantity, \
           raw_reserved_quantity, raw_incoming_quantity) \
         values ($1, $2, $2, $3, $4, $5, 0, $6, $7, $8, $9)",
    )
    .bind(&id)
    .bind(now())
    .bind(item)
    .bind(&level.location_id)
    .bind(stocked)
    .bind(incoming)
    .bind(raw(stocked))
    .bind(raw(0))
    .bind(raw(incoming))
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

pub async fn create(
    State(state): State<Shared>,
    Path(item): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create inventory level",
        |state, parts, body| async move { create_level(&state, &parts, &body, &item).await },
    )
    .await
}

/// `/admin/inventory-items/:id/location-levels/:location_id`: the update and the deletion here,
/// every other method forwarded.
pub async fn level(
    State(state): State<Shared>,
    Path((item, location)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "update inventory level",
            |state, parts, body| async move {
                update_level(&state, &parts, &body, &item, &location).await
            },
        )
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(
            state,
            req,
            "delete inventory level",
            |state, parts, body| async move {
                delete_level(&state, &parts, &body, &item, &location).await
            },
        )
        .await;
    }
    state.upstream.forward(req).await
}

async fn create_level(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    item: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(item) {
        return Ok(None);
    }
    let Some((events, node)) = prelude(state, parts, RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    if !checked(&node) {
        return Ok(None);
    }
    let Some(level) = object_body(parts, body).and_then(|b| level_body(&b, true)) else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    // `validateInventoryLocationsStep` runs before the insert.
    if !location_live(&mut tx, &level.location_id).await? {
        return Ok(Some(crate::medusa_http::not_found(format!(
            "Stock locations with ids: {} was not found",
            level.location_id
        ))));
    }
    let item_row: bool =
        sqlx::query_scalar("select exists(select 1 from inventory_item where id = $1)")
            .bind(item)
            .fetch_one(&mut *tx)
            .await?;
    let exists: bool = sqlx::query_scalar(
        "select exists(select 1 from inventory_level where inventory_item_id = $1 \
           and location_id = $2 and deleted_at is null)",
    )
    .bind(item)
    .bind(&level.location_id)
    .fetch_one(&mut *tx)
    .await?;
    if exists || !item_row {
        // The unique index or the foreign key refuses the insert: Postgres' error as
        // `dbErrorMapper` writes it, rolled back.
        let attempt = insert(&mut tx, item, &level).await;
        return Ok(attempt
            .err()
            .and_then(|err| crate::inventory_depth::db_error(&err)));
    }
    if !item_live(&mut tx, item).await? {
        return Ok(None);
    }
    let id = insert(&mut tx, item, &level).await?;
    tx.commit().await?;

    let mut published = Published::new();
    published.module(
        "inventory.inventory-level.created",
        "inventory",
        "inventory_level",
        "created",
        &id,
    );
    published.workflow("inventory-level.created", &id);
    published
        .emit(events, &format!("inventory level {id} created"))
        .await;
    item_answer(state, item, &node, |item| json!({ "inventory_item": item })).await
}

/// The item's live level at the location, locked, with its quantities when each column and its
/// raw value are the same plain whole number; `Ok(None)` when there is none, `Some(None)` for a
/// level this port does not write.
pub(super) async fn stored_level(
    tx: &mut Transaction<'_, Postgres>,
    item: &str,
    location: &str,
) -> Result<Option<Option<(String, i64, i64, i64)>>, sqlx::Error> {
    let row = sqlx::query(
        "select id, stocked_quantity::text as s, reserved_quantity::text as r, \
           incoming_quantity::text as i, raw_stocked_quantity as rs, \
           raw_reserved_quantity as rr, raw_incoming_quantity as ri \
         from inventory_level where inventory_item_id = $1 and location_id = $2 \
           and deleted_at is null for update",
    )
    .bind(item)
    .bind(location)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let plain = |column: &str, raw_column: &str| -> Option<i64> {
        let text: String = row.get(column);
        let n: i64 = text.parse().ok()?;
        let stored: Value = row.get(raw_column);
        ((0..1 << 53).contains(&n) && stored == raw(n)).then_some(n)
    };
    Ok(Some(
        match (plain("s", "rs"), plain("r", "rr"), plain("i", "ri")) {
            (Some(s), Some(r), Some(i)) => Some((row.get("id"), s, r, i)),
            _ => None,
        },
    ))
}

async fn update_level(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    item: &str,
    location: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(item) || !is_id(location) {
        return Ok(None);
    }
    let Some((events, node)) = prelude(state, parts, RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    if !checked(&node) {
        return Ok(None);
    }
    let Some(new) = object_body(parts, body).and_then(|b| level_body(&b, false)) else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    let level = stored_level(&mut tx, item, location).await?;
    if level.is_none() {
        return Ok(Some(crate::medusa_http::not_found(format!(
            "Item {item} is not stocked at location {location}"
        ))));
    }
    if !item_live(&mut tx, item).await? {
        return Ok(None);
    }
    let Some(Some((id, stocked, _, incoming))) = level else {
        return Ok(None);
    };
    let mut sets = Vec::new();
    let mut values = Vec::new();
    for (column, new, old) in [
        ("stocked_quantity", new.stocked, stocked),
        ("incoming_quantity", new.incoming, incoming),
    ] {
        if let Some(n) = new.filter(|n| *n != old) {
            sets.push(column);
            values.push(n);
        }
    }
    let mut published = Published::new();
    if !sets.is_empty() {
        let mut sql = "update inventory_level set updated_at = $2".to_owned();
        let mut i = 2;
        for column in &sets {
            sql.push_str(&format!(
                ", {column} = ${}, raw_{column} = ${}",
                i + 1,
                i + 2
            ));
            i += 2;
        }
        sql.push_str(" where id = $1");
        let mut q = sqlx::query(&sql).bind(&id).bind(now());
        for n in &values {
            q = q.bind(*n).bind(raw(*n));
        }
        q.execute(&mut *tx).await?;
        published.module(
            "inventory.inventory-level.updated",
            "inventory",
            "inventory_level",
            "updated",
            &id,
        );
    }
    tx.commit().await?;

    published.workflow("inventory-level.updated", &id);
    published
        .emit(events, &format!("inventory level {id} updated"))
        .await;
    item_answer(state, item, &node, |item| json!({ "inventory_item": item })).await
}

async fn delete_level(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    item: &str,
    location: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(item) || !is_id(location) || !body.is_empty() {
        return Ok(None);
    }
    let Some((events, node)) = prelude(state, parts, RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    if !checked(&node) {
        return Ok(None);
    }

    let mut tx = state.db.begin().await?;
    // No level: the route's 404. Reservations: the route's 400. Stock: the workflow's 400.
    // None of them looks at the item.
    let found: Option<(bool, bool)> = sqlx::query_as(
        "select reserved_quantity > 0, stocked_quantity > 0 from inventory_level \
         where inventory_item_id = $1 and location_id = $2 and deleted_at is null",
    )
    .bind(item)
    .bind(location)
    .fetch_optional(&mut *tx)
    .await?;
    let not_allowed = |message: String| {
        Some(crate::medusa_http::json(
            axum::http::StatusCode::BAD_REQUEST,
            &json!({ "type": "not_allowed", "message": message }),
        ))
    };
    match found {
        None => {
            return Ok(Some(crate::medusa_http::not_found(format!(
                "Inventory Level for Item {item} at Location {location} not found"
            ))));
        }
        Some((true, _)) => {
            return Ok(not_allowed(format!(
                "Cannot remove Inventory Level {item} at Location {location} because there are \
                 reservations at location"
            )));
        }
        Some((false, true)) => {
            return Ok(not_allowed(format!(
                "Cannot remove Inventory Levels for {location} because there are stocked items \
                 at the locations. Use force flag to delete anyway."
            )));
        }
        Some((false, false)) => {}
    }
    if !item_live(&mut tx, item).await? {
        return Ok(None);
    }
    let Some(Some((id, stocked, reserved, _))) = stored_level(&mut tx, item, location).await?
    else {
        return Ok(None);
    };
    if reserved > 0 || stocked > 0 {
        return Ok(None);
    }
    let now = now();
    sqlx::query("update inventory_level set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(&id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut published = Published::new();
    published.module(
        "inventory.inventory-level.deleted",
        "inventory",
        "inventory_level",
        "deleted",
        &id,
    );
    published.workflow("inventory-level.deleted", &id);
    published
        .emit(events, &format!("inventory level {id} deleted"))
        .await;
    let level_id = id.clone();
    item_answer(state, item, &node, move |item| {
        json!({ "id": level_id, "object": "inventory-level", "deleted": true, "parent": item })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(v: Value, create: bool) -> Option<LevelBody> {
        level_body(v.as_object().unwrap(), create)
    }

    #[test]
    fn bodies() {
        assert_eq!(
            body(
                json!({"location_id": "sloc_1", "stocked_quantity": 4}),
                true
            ),
            Some(LevelBody {
                location_id: "sloc_1".into(),
                stocked: Some(4),
                incoming: None
            })
        );
        assert!(body(json!({"stocked_quantity": 4}), true).is_none());
        assert!(body(json!({"location_id": "sloc_1"}), false).is_none());
        assert_eq!(
            body(json!({"incoming_quantity": 0}), false),
            Some(LevelBody {
                location_id: String::new(),
                stocked: None,
                incoming: Some(0)
            })
        );
        assert!(body(json!({"stocked_quantity": 2.5}), false).is_none());
        assert!(body(json!({"stocked_quantity": -1}), false).is_none());
        assert!(body(json!({"reserved_quantity": 1}), false).is_none());
        assert_eq!(body(json!({}), false), Some(LevelBody::default()));
    }
}
