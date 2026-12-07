//! `POST /admin/inventory-items/:id/location-levels/batch` and
//! `POST /admin/inventory-items/location-levels/batch`, as Medusa 2.23 answers them
//! (`api/admin/inventory-items/[id]/location-levels/batch/route.js`,
//! `api/admin/inventory-items/location-levels/batch/route.js`,
//! `batchInventoryItemLevelsWorkflow` of `@medusajs/core-flows/inventory`). Notes:
//! `rust/research/catalog-small.md`.
//!
//! The workflow runs three branches in parallel: `createInventoryLevelsStep` (the module's
//! `createInventoryLevels`; neither the item nor the location is checked),
//! `updateInventoryLevelsStep` (`updateInventoryLevels` by item and location) and
//! `deleteInventoryLevelsWorkflow` (the live levels with those ids, any item's; refused when one
//! has reservations, or stock without `force`; incoming stock is not read, so it does not stop
//! the deletion; then soft deleted). Events: `inventory-level.created` / `.updated` /
//! `.deleted` with `{ id }` per level, and the module's own for rows it wrote
//! (`inventory.inventory-level.updated` only when a quantity changes). The answer is
//! `{ created, updated, deleted }`: the module's serialized levels and the `delete` list as sent.
//! The item route passes `delete ?? []`; the global route passes its body as is, so without
//! `delete` the answer has no `deleted` key.
//!
//! The serialized level is the row with its big numbers (`raw_*` after `inventory_item_id`, the
//! numbers last). An updated level also carries `inventory_item: { id, reserved_quantity: null,
//! stocked_quantity: null }` after `inventory_item_id` and `available_quantity` before the
//! numbers, computed from the quantities the level had before the update (as recorded).
//!
//! Answered here: at most one thing to do per request (one level to create, one to update or one
//! id to delete; an id that matches no live level deletes nothing), whole quantities (as
//! [`super::levels`]), a create at a live location for a live item that has no live level there,
//! an update of an item's live level without `id`, and a deletion the workflow allows. Left to
//! Medusa: several levels in one request (the branches run in parallel), a create the module
//! would make on a deleted or unknown item or location, an update with `id` or of a level that is
//! not there, any query string, unknown keys, a cookie or a credential other than an admin bearer
//! token.
//!
//! Errors answered (nothing written): a create of a level the item already has there, or for an
//! item with no row (the unique index or the foreign key, as `dbErrorMapper` writes them, the
//! insert rolled back); an update of a level that is not there (`ensureInventoryLevels`' `404 Item
//! <item> is not stocked at location <location>`); a deletion the workflow refuses (`400
//! not_allowed`: reservations, then stock without `force`).

use super::levels::{LevelBody, insert, level_body, location_live, stored_level};
use super::{Published, object_body, raw};
use crate::store::{cart_items::now, is_id, reply};
use crate::{Shared, auth_routes, events::Events, medusa_http::iso};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

type Answer = Result<Option<Response>, sqlx::Error>;

pub async fn item_batch(
    State(state): State<Shared>,
    Path(item): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(state, req, "inventory levels batch", |s, p, b| async move {
        run(&s, &p, &b, Some(&item)).await
    })
    .await
}

pub async fn batch(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(state, req, "inventory levels batch", |s, p, b| async move {
        run(&s, &p, &b, None).await
    })
    .await
}

/// The one thing a body asks for.
#[derive(Debug, PartialEq)]
enum Op {
    Nothing,
    Create(String, LevelBody),
    Update(String, LevelBody),
    Delete(String),
}

/// A batch body: `create`, `update`, `delete`, `force`. `item` is the route's item; the global
/// route names the item in each level.
fn parse(body: &Map<String, Value>, item: Option<&str>) -> Option<(Op, bool, Option<Vec<Value>>)> {
    let mut op = Op::Nothing;
    let mut force = false;
    let mut deleted = None;
    let mut count = 0;
    for (k, v) in body {
        match k.as_str() {
            "force" => force = v.as_bool()?,
            "delete" => {
                let list = v.as_array()?;
                for id in list {
                    let id = id.as_str().filter(|s| is_id(s))?;
                    op = Op::Delete(id.to_owned());
                    count += 1;
                }
                deleted = Some(list.clone());
            }
            "create" | "update" => {
                for level in v.as_array()? {
                    let mut m = level.as_object()?.clone();
                    let owner = match item {
                        Some(item) => item.to_owned(),
                        None => {
                            let id = m.shift_remove("inventory_item_id")?;
                            id.as_str().filter(|s| is_id(s))?.to_owned()
                        }
                    };
                    let parsed = if k == "create" {
                        Op::Create(owner, level_body(&m, true)?)
                    } else {
                        let location = m.shift_remove("location_id")?;
                        let location = location.as_str().filter(|s| is_id(s))?.to_owned();
                        let mut new = level_body(&m, false)?;
                        new.location_id = location;
                        Op::Update(owner, new)
                    };
                    op = parsed;
                    count += 1;
                }
            }
            _ => return None,
        }
    }
    (count <= 1).then_some((op, force, deleted))
}

/// What the writes need: Medusa's bus, no cookie, no query, an admin.
async fn prelude<'a>(state: &'a Shared, parts: &Parts) -> Option<&'a Events> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) || parts.uri.query().is_some() {
        return None;
    }
    crate::admin::admin_user(state, &parts.headers).await?;
    Some(events)
}

async fn item_live(tx: &mut Transaction<'_, Postgres>, id: &str) -> Result<bool, sqlx::Error> {
    let found: Option<String> = sqlx::query_scalar(
        "select id from inventory_item where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(found.is_some())
}

/// The serialized level (`baseRepository_.serialize`), from its row and its whole quantities.
async fn level_dto(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    (stocked, reserved, incoming): (i64, i64, i64),
    updated: Option<i64>,
) -> Result<Value, sqlx::Error> {
    let row = sqlx::query(
        "select id, location_id, metadata, inventory_item_id, created_at, updated_at, deleted_at \
         from inventory_level where id = $1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    let date = |c: &str| -> Value {
        row.get::<Option<chrono::DateTime<chrono::Utc>>, _>(c)
            .map_or(Value::Null, |d| iso(d).into())
    };
    let item: String = row.get("inventory_item_id");
    let mut m = Map::new();
    m.insert("id".into(), row.get::<String, _>("id").into());
    m.insert(
        "location_id".into(),
        row.get::<String, _>("location_id").into(),
    );
    m.insert(
        "metadata".into(),
        row.get::<Option<Value>, _>("metadata")
            .unwrap_or(Value::Null),
    );
    m.insert("inventory_item_id".into(), item.clone().into());
    if updated.is_some() {
        m.insert(
            "inventory_item".into(),
            json!({ "id": item, "reserved_quantity": null, "stocked_quantity": null }),
        );
    }
    m.insert("raw_stocked_quantity".into(), raw(stocked));
    m.insert("raw_reserved_quantity".into(), raw(reserved));
    m.insert("raw_incoming_quantity".into(), raw(incoming));
    m.insert("created_at".into(), date("created_at"));
    m.insert("updated_at".into(), date("updated_at"));
    m.insert("deleted_at".into(), date("deleted_at"));
    if let Some(available) = updated {
        m.insert("available_quantity".into(), available.into());
    }
    m.insert("stocked_quantity".into(), stocked.into());
    m.insert("reserved_quantity".into(), reserved.into());
    m.insert("incoming_quantity".into(), incoming.into());
    Ok(Value::Object(m))
}

async fn run(state: &Shared, parts: &Parts, body: &[u8], item: Option<&str>) -> Answer {
    if item.is_some_and(|i| !is_id(i)) {
        return Ok(None);
    }
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    let Some((op, force, deleted)) = parse(&body, item) else {
        return Ok(None);
    };
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let mut created = Vec::new();
    let mut updated = Vec::new();
    let mut published = Published::new();
    let mut tx = state.db.begin().await?;
    match &op {
        Op::Nothing => {}
        Op::Create(owner, level) => {
            let exists = stored_level(&mut tx, owner, &level.location_id)
                .await?
                .is_some();
            let item_row: bool =
                sqlx::query_scalar("select exists(select 1 from inventory_item where id = $1)")
                    .bind(owner)
                    .fetch_one(&mut *tx)
                    .await?;
            if exists || !item_row {
                let attempt = insert(&mut tx, owner, level).await;
                return Ok(attempt
                    .err()
                    .and_then(|err| crate::inventory_depth::db_error(&err)));
            }
            if !item_live(&mut tx, owner).await?
                || !location_live(&mut tx, &level.location_id).await?
            {
                return Ok(None);
            }
            if stored_level(&mut tx, owner, &level.location_id)
                .await?
                .is_some()
            {
                return Ok(None);
            }
            let id = insert(&mut tx, owner, level).await?;
            let quantities = (level.stocked.unwrap_or(0), 0, level.incoming.unwrap_or(0));
            created.push(level_dto(&mut tx, &id, quantities, None).await?);
            published.module(
                "inventory.inventory-level.created",
                "inventory",
                "inventory_level",
                "created",
                &id,
            );
            published.workflow("inventory-level.created", &id);
        }
        Op::Update(owner, new) => {
            let stored = stored_level(&mut tx, owner, &new.location_id).await?;
            if stored.is_none() {
                return Ok(Some(crate::medusa_http::not_found(format!(
                    "Item {owner} is not stocked at location {}",
                    new.location_id
                ))));
            }
            if !item_live(&mut tx, owner).await? {
                return Ok(None);
            }
            let Some(Some((id, stocked, reserved, incoming))) = stored else {
                return Ok(None);
            };
            let stocked_new = new.stocked.unwrap_or(stocked);
            let incoming_new = new.incoming.unwrap_or(incoming);
            let mut sets = Vec::new();
            for (column, value, old) in [
                ("stocked_quantity", stocked_new, stocked),
                ("incoming_quantity", incoming_new, incoming),
            ] {
                if value != old {
                    sets.push((column, value));
                }
            }
            if !sets.is_empty() {
                let mut sql = "update inventory_level set updated_at = $2".to_owned();
                for (i, (column, _)) in sets.iter().enumerate() {
                    sql.push_str(&format!(
                        ", {column} = ${}, raw_{column} = ${}",
                        3 + 2 * i,
                        4 + 2 * i
                    ));
                }
                sql.push_str(" where id = $1");
                let mut q = sqlx::query(&sql).bind(&id).bind(now());
                for (_, value) in &sets {
                    q = q.bind(*value).bind(raw(*value));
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
            let quantities = (stocked_new, reserved, incoming_new);
            updated.push(level_dto(&mut tx, &id, quantities, Some(stocked - reserved)).await?);
            published.workflow("inventory-level.updated", &id);
        }
        Op::Delete(id) => {
            let found: Option<(String, String)> = sqlx::query_as(
                "select inventory_item_id, location_id from inventory_level \
                 where id = $1 and deleted_at is null",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((owner, location)) = found {
                // `validateInventoryLevelsDelete` reads `stocked_quantity` and
                // `reserved_quantity` (not `incoming_quantity`).
                let (has_reserved, has_stock): (bool, bool) = sqlx::query_as(
                    "select reserved_quantity > 0, stocked_quantity > 0 from inventory_level \
                     where id = $1",
                )
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
                let not_allowed = |message: String| {
                    Ok(Some(crate::medusa_http::json(
                        axum::http::StatusCode::BAD_REQUEST,
                        &serde_json::json!({ "type": "not_allowed", "message": message }),
                    )))
                };
                if has_reserved {
                    return not_allowed(format!(
                        "Cannot remove Inventory Levels for {location} because there are reserved \
                         or incoming items at the locations"
                    ));
                }
                if has_stock && !force {
                    return not_allowed(format!(
                        "Cannot remove Inventory Levels for {location} because there are stocked \
                         items at the locations. Use force flag to delete anyway."
                    ));
                }
                let Some(Some((level, stocked, reserved, _))) =
                    stored_level(&mut tx, &owner, &location).await?
                else {
                    return Ok(None);
                };
                if level != *id || reserved > 0 || (stocked > 0 && !force) {
                    return Ok(None);
                }
                sqlx::query(
                    "update inventory_level set deleted_at = $2, updated_at = $2 where id = $1",
                )
                .bind(id)
                .bind(now())
                .execute(&mut *tx)
                .await?;
                published.module(
                    "inventory.inventory-level.deleted",
                    "inventory",
                    "inventory_level",
                    "deleted",
                    id,
                );
                published.workflow("inventory-level.deleted", id);
            }
        }
    }
    tx.commit().await?;
    published.emit(events, "inventory levels batch").await;
    let mut answer = Map::new();
    answer.insert("created".into(), Value::Array(created));
    answer.insert("updated".into(), Value::Array(updated));
    match (item, deleted) {
        (_, Some(list)) => {
            answer.insert("deleted".into(), Value::Array(list));
        }
        (Some(_), None) => {
            answer.insert("deleted".into(), json!([]));
        }
        (None, None) => {}
    }
    Ok(reply(StatusCode::OK, Value::Object(answer)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(v: Value, item: Option<&str>) -> Option<(Op, bool, Option<Vec<Value>>)> {
        parse(v.as_object().unwrap(), item)
    }

    #[test]
    fn bodies() {
        let (op, force, deleted) = p(json!({}), Some("iitem_1")).unwrap();
        assert_eq!((op, force, deleted), (Op::Nothing, false, None));
        let (op, ..) = p(
            json!({"create": [{"location_id": "sloc_1", "stocked_quantity": 5}]}),
            Some("iitem_1"),
        )
        .unwrap();
        assert!(matches!(op, Op::Create(ref i, ref l) if i == "iitem_1" && l.stocked == Some(5)));
        let (op, ..) = p(
            json!({"update": [{"inventory_item_id": "iitem_2", "location_id": "sloc_1",
                               "incoming_quantity": 0}]}),
            None,
        )
        .unwrap();
        assert!(matches!(op, Op::Update(ref i, ref l)
            if i == "iitem_2" && l.location_id == "sloc_1" && l.incoming == Some(0)));
        let (op, force, deleted) = p(json!({"delete": ["ilev_1"], "force": true}), None).unwrap();
        assert_eq!(op, Op::Delete("ilev_1".into()));
        assert!(force);
        assert_eq!(deleted, Some(vec![json!("ilev_1")]));
        // Two things at once, an update with `id`, unknown keys, the item named on the item route.
        assert!(p(json!({"delete": ["a", "b"]}), None).is_none());
        assert!(
            p(
                json!({"delete": ["a"], "create": [{"location_id": "s"}]}),
                Some("i")
            )
            .is_none()
        );
        assert!(
            p(
                json!({"update": [{"id": "x", "location_id": "s"}]}),
                Some("i")
            )
            .is_none()
        );
        assert!(p(json!({"x": 1}), Some("i")).is_none());
        assert!(
            p(
                json!({"create": [{"inventory_item_id": "i", "location_id": "s"}]}),
                Some("i")
            )
            .is_none()
        );
        assert!(p(json!({"create": [{"location_id": "s"}]}), None).is_none());
    }
}
