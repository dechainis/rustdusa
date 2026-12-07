//! Creating, updating and deleting inventory items (`api/admin/inventory-items/route.js` and
//! `[id]/route.js`).
//!
//! - `POST /admin/inventory-items`: `createInventoryItemsWorkflow`. The item is created (the ORM's
//!   `inventory.inventory-item.created`), then its `location_levels` through
//!   `createInventoryLevelsWorkflow` (see [`super::levels`]), then `inventory-item.created`.
//!   Answered with at most one level: several levels made in one millisecond get ULIDs in no
//!   stable order. A `sku` a live item already has is the unique index's 400 (the item is
//!   inserted first), as `dbErrorMapper` writes it; then an unknown or deleted location is
//!   `validateInventoryLocationsStep`'s 404 (`Stock locations with ids: <id> was not found`), the
//!   item removed again by the compensation: nothing is written or published.
//! - `POST /admin/inventory-items/:id`: `updateInventoryItemsWorkflow` (no live item: `404
//!   InventoryItem with id "<id>" not found`; a taken sku: the unique index's 400). The columns that change
//!   are written, with `updated_at` and `inventory.inventory-item.updated`; nothing is written and
//!   no module event is published when nothing changes (the ORM sees no change), but
//!   `inventory-item.updated` always is. `metadata` is merged into what is stored
//!   (`mergeObjectProperties`): answered only when nothing is stored yet.
//! - `DELETE /admin/inventory-items/:id`: `deleteInventoryItemWorkflow`. A live item is soft
//!   deleted (`inventory.inventory-item.deleted`); an id with no live item writes nothing. Both
//!   publish `inventory-item.deleted` and answer `{ id, object: "inventory_item", deleted: true }`.
//!   The route has no query validator: a query is ignored.
//!   Answered only when nothing would cascade: no live level, no live reservation, no live link
//!   to a variant (`removeRemoteLinkStep`).
//!
//! The answer of a create or update is the item read again (`refetchInventoryItem`) with the
//! trees [`crate::admin_catalog::inventory::checked`] accepts.

use super::{
    Published, integer, item_answer, metadata, object_body, only_keys, prelude, text,
};
use crate::admin_catalog::inventory::{RETRIEVE_CONFIG, checked};
use crate::store::{cart_items::now, is_id, new_id};
use crate::{Shared, auth_routes, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

/// The text columns of an item, as the validators take them (`string().nullish()`).
const TEXT: [&str; 9] = [
    "sku",
    "origin_country",
    "hs_code",
    "mid_code",
    "material",
    "description",
    "title",
    "thumbnail",
    "unit_of_measure",
];
/// The `integer` columns (`model.number()`).
const INTS: [&str; 4] = ["weight", "length", "height", "width"];

/// The columns a create or update body sets, as given.
#[derive(Debug, Default)]
struct ItemBody {
    text: Vec<(&'static str, Option<String>)>,
    ints: Vec<(&'static str, Option<i32>)>,
    requires_shipping: Option<bool>,
    metadata: Option<Option<Map<String, Value>>>,
    levels: Vec<super::levels::LevelBody>,
}

impl ItemBody {
    fn text(&self, name: &str) -> Option<&Option<String>> {
        self.text.iter().find(|(k, _)| *k == name).map(|(_, v)| v)
    }
}

/// `AdminCreateInventoryItem` (with `location_levels`) or `AdminUpdateInventoryItem`.
fn item_body(body: &Map<String, Value>, create: bool) -> Option<ItemBody> {
    let mut keys: Vec<&str> = TEXT.iter().chain(INTS.iter()).copied().collect();
    keys.extend(["requires_shipping", "metadata"]);
    if create {
        keys.push("location_levels");
    }
    if !only_keys(body, &keys) {
        return None;
    }
    let mut out = ItemBody::default();
    for name in TEXT {
        if let Some(v) = body.get(name) {
            out.text.push((name, text(v)?));
        }
    }
    for name in INTS {
        if let Some(v) = body.get(name) {
            out.ints.push((name, integer(v)?));
        }
    }
    if let Some(v) = body.get("requires_shipping") {
        out.requires_shipping = Some(v.as_bool()?);
    }
    if let Some(v) = body.get("metadata") {
        out.metadata = Some(metadata(v)?);
    }
    if let Some(v) = body.get("location_levels") {
        let list = v.as_array()?;
        if list.len() > 1 {
            return None;
        }
        for level in list {
            out.levels
                .push(super::levels::level_body(level.as_object()?, true)?);
        }
    }
    Some(out)
}

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create inventory item",
        |state, parts, body| async move { create_item(&state, &parts, &body).await },
    )
    .await
}

/// `/admin/inventory-items/:id`: the read in [`crate::admin_catalog::inventory::retrieve`], the
/// update and the deletion here, every other method forwarded.
pub async fn item(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return crate::admin_catalog::inventory::retrieve(State(state), Path(id), req).await;
    }
    if method == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "update inventory item",
            |state, parts, body| async move { update_item(&state, &parts, &body, &id).await },
        )
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(
            state,
            req,
            "delete inventory item",
            |state, parts, body| async move { delete_item(&state, &parts, &body, &id).await },
        )
        .await;
    }
    state.upstream.forward(req).await
}

/// Whether a live item other than `except` holds this sku (the unique index on live items).
async fn sku_taken(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    sku: &str,
    except: Option<&str>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from inventory_item where sku = $1 and deleted_at is null \
           and id is distinct from $2)",
    )
    .bind(sku)
    .bind(except)
    .fetch_one(&mut **tx)
    .await
}

async fn create_item(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some((events, node)) = prelude(state, parts, RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    if !checked(&node) {
        return Ok(None);
    }
    let Some(new) = object_body(parts, body).and_then(|b| item_body(&b, true)) else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    let sku_conflict = match new.text("sku") {
        Some(Some(sku)) => sku_taken(&mut tx, sku, None).await?,
        _ => false,
    };
    // `createInventoryItemsStep` runs first: a taken sku fails there (below, on the insert);
    // otherwise `validateInventoryLocationsStep` refuses a location that is not live, and the
    // compensation removes the item.
    if !sku_conflict {
        for level in &new.levels {
            if !super::levels::location_live(&mut tx, &level.location_id).await? {
                return Ok(Some(medusa_http::not_found(format!(
                    "Stock locations with ids: {} was not found",
                    level.location_id
                ))));
            }
        }
    }
    let id = new_id("iitem");
    let now = now();
    let mut columns = vec![
        "id",
        "created_at",
        "updated_at",
        "requires_shipping",
        "metadata",
    ];
    for (name, _) in &new.text {
        columns.push(name);
    }
    for (name, _) in &new.ints {
        columns.push(name);
    }
    let placeholders: Vec<String> = (1..=columns.len()).map(|i| format!("${i}")).collect();
    let query_text = format!(
        "insert into inventory_item ({}) values ({})",
        columns.join(", "),
        placeholders.join(", ")
    );
    let mut q = sqlx::query(&query_text)
        .bind(&id)
        .bind(now)
        .bind(now)
        .bind(new.requires_shipping.unwrap_or(true))
        .bind(new.metadata.clone().flatten().map(Value::Object));
    for (_, v) in &new.text {
        q = q.bind(v.clone());
    }
    for (_, v) in &new.ints {
        q = q.bind(*v);
    }
    let inserted = q.execute(&mut *tx).await;
    if let Err(err) = &inserted
        && let Some(answer) = crate::inventory_depth::db_error(err)
    {
        return Ok(Some(answer));
    }
    inserted?;
    if sku_conflict {
        // The index did not refuse what the check found: left to Medusa (rolled back).
        return Ok(None);
    }

    let mut published = Published::new();
    published.module(
        "inventory.inventory-item.created",
        "inventory",
        "inventory_item",
        "created",
        &id,
    );
    let mut level_ids = Vec::new();
    for level in &new.levels {
        let level_id = super::levels::insert(&mut tx, &id, level).await?;
        published.module(
            "inventory.inventory-level.created",
            "inventory",
            "inventory_level",
            "created",
            &level_id,
        );
        level_ids.push(level_id);
    }
    tx.commit().await?;

    for level_id in &level_ids {
        published.workflow("inventory-level.created", level_id);
    }
    published.workflow("inventory-item.created", &id);
    published
        .emit(events, &format!("inventory item {id} created"))
        .await;
    item_answer(state, &id, &node, |item| json!({ "inventory_item": item })).await
}

async fn update_item(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    let Some((events, node)) = prelude(state, parts, RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    if !checked(&node) {
        return Ok(None);
    }
    let Some(new) = object_body(parts, body).and_then(|b| item_body(&b, false)) else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    let stored = sqlx::query(&format!(
        "select {}, {}, requires_shipping, metadata from inventory_item \
         where id = $1 and deleted_at is null for update",
        TEXT.join(", "),
        INTS.join(", ")
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    // A deleted or unknown item: the module's update finds no row.
    let Some(stored) = stored else {
        return Ok(Some(medusa_http::not_found(format!(
            "InventoryItem with id \"{id}\" not found"
        ))));
    };

    // The columns that change, with their values, in the order of the body's checks.
    let mut text_changes: Vec<(&str, Option<String>)> = Vec::new();
    for (name, value) in &new.text {
        if stored.get::<Option<String>, _>(*name) != *value {
            text_changes.push((name, value.clone()));
        }
    }
    // A taken sku: the unique index refuses the update (mapped below).
    let sku_conflict = match new.text("sku") {
        Some(Some(sku)) if text_changes.iter().any(|(k, _)| *k == "sku") => {
            sku_taken(&mut tx, sku, Some(id)).await?
        }
        _ => false,
    };
    let mut int_changes: Vec<(&str, Option<i32>)> = Vec::new();
    for (name, value) in &new.ints {
        if stored.get::<Option<i32>, _>(*name) != *value {
            int_changes.push((name, *value));
        }
    }
    let shipping_change = new
        .requires_shipping
        .filter(|v| *v != stored.get::<bool, _>("requires_shipping"));
    let metadata_change = match &new.metadata {
        None => None,
        Some(value) => {
            // Merged into what is stored: only the case with nothing stored is ported.
            if stored.get::<Option<Value>, _>("metadata").is_some() {
                return Ok(None);
            }
            value.clone().map(Value::Object)
        }
    };

    let changed = !text_changes.is_empty()
        || !int_changes.is_empty()
        || shipping_change.is_some()
        || metadata_change.is_some();
    let mut published = Published::new();
    if changed {
        let mut sets = vec!["updated_at = $2".to_owned()];
        let mut n = 2;
        let mut next = |name: &str| {
            n += 1;
            format!("{name} = ${n}")
        };
        for (name, _) in &text_changes {
            sets.push(next(name));
        }
        for (name, _) in &int_changes {
            sets.push(next(name));
        }
        if shipping_change.is_some() {
            sets.push(next("requires_shipping"));
        }
        if metadata_change.is_some() {
            sets.push(next("metadata"));
        }
        let sql = format!(
            "update inventory_item set {} where id = $1",
            sets.join(", ")
        );
        let mut q = sqlx::query(&sql).bind(id).bind(now());
        for (_, v) in &text_changes {
            q = q.bind(v.clone());
        }
        for (_, v) in &int_changes {
            q = q.bind(*v);
        }
        if let Some(v) = shipping_change {
            q = q.bind(v);
        }
        if let Some(v) = &metadata_change {
            q = q.bind(v.clone());
        }
        let updated = q.execute(&mut *tx).await;
        if let Err(err) = &updated
            && let Some(answer) = crate::inventory_depth::db_error(err)
        {
            return Ok(Some(answer));
        }
        updated?;
        if sku_conflict {
            return Ok(None);
        }
        published.module(
            "inventory.inventory-item.updated",
            "inventory",
            "inventory_item",
            "updated",
            id,
        );
    }
    tx.commit().await?;

    published.workflow("inventory-item.updated", id);
    published
        .emit(events, &format!("inventory item {id} updated"))
        .await;
    item_answer(state, id, &node, |item| json!({ "inventory_item": item })).await
}

async fn delete_item(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    // The route has no `validateAndTransformQuery`: the query is ignored.
    let Some(events) = super::bare_prelude_any_query(state, parts, body).await else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    let live: Option<String> = sqlx::query_scalar(
        "select id from inventory_item where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    // What the soft delete would cascade to, or the link step remove: left to Medusa.
    let cascades: bool = sqlx::query_scalar(
        "select exists(select 1 from inventory_level where inventory_item_id = $1 \
           and deleted_at is null) \
         or exists(select 1 from reservation_item where inventory_item_id = $1 \
           and deleted_at is null) \
         or exists(select 1 from product_variant_inventory_item where inventory_item_id = $1 \
           and deleted_at is null)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if cascades {
        return Ok(None);
    }
    let mut published = Published::new();
    if live.is_some() {
        let now = now();
        sqlx::query("update inventory_item set deleted_at = $2, updated_at = $2 where id = $1")
            .bind(id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        published.module(
            "inventory.inventory-item.deleted",
            "inventory",
            "inventory_item",
            "deleted",
            id,
        );
    }
    tx.commit().await?;

    published.workflow("inventory-item.deleted", id);
    published
        .emit(events, &format!("inventory item {id} deleted"))
        .await;
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "id": id, "object": "inventory_item", "deleted": true }),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(v: Value) -> Option<ItemBody> {
        item_body(v.as_object().unwrap(), true)
    }

    #[test]
    fn bodies() {
        let b = body(
            json!({"sku": "A", "title": null, "weight": 3, "requires_shipping": false,
                            "metadata": {"a": 1.0}}),
        )
        .unwrap();
        assert_eq!(b.text("sku"), Some(&Some("A".to_owned())));
        assert_eq!(b.ints, vec![("weight", Some(3))]);
        assert_eq!(
            b.metadata,
            Some(Some(json!({"a": 1}).as_object().unwrap().clone()))
        );
        assert!(body(json!({"foo": 1})).is_none());
        assert!(body(json!({"weight": 2.5})).is_none());
        assert!(body(json!({"sku": 1})).is_none());
        assert!(body(json!({"requires_shipping": null})).is_none());
        assert!(
            body(json!({"location_levels": [{"location_id": "a"}, {"location_id": "b"}]}))
                .is_none()
        );
        assert_eq!(
            body(json!({"location_levels": []})).unwrap().levels.len(),
            0
        );
        assert_eq!(
            body(json!({"location_levels": [{"location_id": "a"}]}))
                .unwrap()
                .levels
                .len(),
            1
        );
        assert!(item_body(json!({"location_levels": []}).as_object().unwrap(), false).is_none());
    }
}
