//! The Admin API writes of reservations (`api/admin/reservations`), as the inventory module does
//! them (`createReservationItems_`, `updateReservationItems_`, `softDeleteReservationItems_`):
//!
//! - `POST /admin/reservations` (`createReservationsWorkflow`): `ensureInventoryLevels` with
//!   `validateQuantityAtLocation` (no live level: `404 Item <item> is not stocked at location
//!   <location>`; `stocked - reserved` below the quantity: `400 Not enough stock available for
//!   item <item> at location <location>`), the reservation (`allow_backorder` false, `raw_quantity`
//!   its big number), the level's `reserved_quantity` raised by the quantity
//!   (`inventory.reservation-item.created`, `inventory.inventory-level.updated`,
//!   `reservation-item.created`).
//! - `POST /admin/reservations/:id` (`updateReservationsWorkflow`): an unknown or deleted id is
//!   `400 Reservation item with id <id> not found`. Moving it takes its quantity off the old level
//!   and puts the new one (or the old) on the new level; otherwise a new quantity moves the level
//!   by the difference. Availability is checked at the (new) location for the **increase only**
//!   (`max(new - old, 0)`, also when it moves: Medusa's own arithmetic). `metadata` is merged,
//!   the row written only when a column changes; `reservation-item.updated` always.
//! - `DELETE /admin/reservations/:id` (`deleteReservationsWorkflow`): soft deleted, its quantity
//!   taken off the level (`inventory.reservation-item.deleted`, `.inventory-level.updated`), and
//!   `reservation-item.deleted` for any id (nothing else when it is not live).
//!
//! The answers read the reservation again (`refetchReservation`, as
//! [`super::reservations`] reads it). The inventory steps hold Medusa's lock on the item while
//! they write (`locking.execute`): with the default in-memory locking nothing outside Node can
//! share it (rustdusa locks the level rows instead); with any other provider every write here
//! goes to Medusa.
//!
//! Left to Medusa: quantities that are not whole numbers from 1 to 2^53, `allow_backorder`,
//! `external_id` and every key the strict validators refuse, `metadata: {}`, levels whose
//! quantities are not plain whole numbers, a level missing at the old location of a move, and an
//! update or deletion on a reservation whose level is gone.

use super::levels::stored_level;
use super::reservations::{RETRIEVE_CONFIG, checked, reservations};
use super::{Published, bare_prelude, metadata, object_body, prelude, quantity, raw, text};
use crate::store::{is_id, new_id, reply};
use crate::{Shared, auth_routes, fields::Node, locking::Locking, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

type Answer = Result<Option<Response>, sqlx::Error>;

const SOURCE: &str = "inventory";

fn not_stocked(item: &str, location: &str) -> Response {
    medusa_http::not_found(format!(
        "Item {item} is not stocked at location {location}"
    ))
}

fn not_enough(item: &str, location: &str) -> Response {
    crate::admin::writes::error(
        400,
        "not_allowed",
        format!("Not enough stock available for item {item} at location {location}"),
    )
}

/// The reservation read again; Medusa's own retrieve when the reader declines.
async fn answer(state: &Shared, parts: &Parts, id: &str, node: &Node) -> Response {
    match reservations(&state.db, &[id.to_owned()], node).await {
        Ok(Some(mut rows)) if rows.len() == 1 => {
            if let Some(res) = reply(StatusCode::OK, json!({ "reservation": rows.pop() })) {
                return res;
            }
        }
        Err(e) => eprintln!("rustdusa: read of reservation {id} after a write: {e}"),
        _ => {}
    }
    let query = parts
        .uri
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let mut req = Request::builder()
        .method(Method::GET)
        .uri(format!("/admin/reservations/{id}{query}"))
        .body(Body::empty())
        .expect("request");
    for (name, value) in &parts.headers {
        if name != header::CONTENT_TYPE && name != header::CONTENT_LENGTH {
            req.headers_mut().append(name, value.clone());
        }
    }
    state.upstream.forward(req).await
}

/// The level's `reserved_quantity` moved by `by`, with its raw value.
async fn move_reserved(
    tx: &mut Transaction<'_, Postgres>,
    level: &str,
    reserved: i64,
    by: i64,
    published: &mut Published,
) -> Result<bool, sqlx::Error> {
    if by == 0 {
        return Ok(true);
    }
    let n = reserved + by;
    if !(0..1 << 53).contains(&n) {
        return Ok(false);
    }
    sqlx::query(
        "update inventory_level set reserved_quantity = $2, raw_reserved_quantity = $3, \
           updated_at = $4 where id = $1",
    )
    .bind(level)
    .bind(n)
    .bind(raw(n))
    .bind(crate::admin::writes::now())
    .execute(&mut **tx)
    .await?;
    published.module(
        "inventory.inventory-level.updated",
        SOURCE,
        "inventory_level",
        "updated",
        level,
    );
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// Create

#[derive(Debug, PartialEq)]
struct NewReservation {
    line_item_id: Option<String>,
    location_id: String,
    inventory_item_id: String,
    quantity: i64,
    description: Option<String>,
    metadata: Option<Map<String, Value>>,
}

fn create_body(body: &Map<String, Value>) -> Option<NewReservation> {
    const KEYS: [&str; 6] = [
        "line_item_id",
        "location_id",
        "inventory_item_id",
        "quantity",
        "description",
        "metadata",
    ];
    if !body.keys().all(|k| KEYS.contains(&k.as_str())) {
        return None;
    }
    let quantity = quantity(body.get("quantity")?).filter(|q| *q >= 1)?;
    let id = |k: &str| text(body.get(k)?).flatten();
    let nullish = |k: &str| body.get(k).map_or(Some(None), text);
    Some(NewReservation {
        line_item_id: nullish("line_item_id")?,
        location_id: id("location_id")?,
        inventory_item_id: id("inventory_item_id")?,
        quantity,
        description: nullish("description")?,
        metadata: match body.get("metadata") {
            None => None,
            Some(v) => metadata(v)?,
        },
    })
}

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(state, req, "create reservation", |s, p, b| async move {
        create_reservation(&s, &p, &b).await
    })
    .await
}

async fn create_reservation(state: &Shared, parts: &Parts, body: &[u8]) -> Answer {
    if !matches!(state.locking, Locking::Memory) {
        return Ok(None);
    }
    let Some((events, node)) = prelude(state, parts, RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    if !checked(&node) {
        return Ok(None);
    }
    let Some(map) = object_body(parts, body) else {
        return Ok(None);
    };
    let Some(new) = create_body(&map) else {
        // A quantity this port does not reserve (a decimal): `ensureInventoryLevels` still
        // refuses an item with no level at the location before it looks at the quantity.
        let ids = (map.get("inventory_item_id"), map.get("location_id"));
        if let (Some(Value::String(item)), Some(Value::String(location))) = ids
            && matches!(map.get("quantity"), Some(Value::Number(_)))
        {
            let mut tx = state.db.begin().await?;
            if stored_level(&mut tx, item, location).await?.is_none() {
                return Ok(Some(not_stocked(item, location)));
            }
        }
        return Ok(None);
    };
    let (item, location) = (&new.inventory_item_id, &new.location_id);
    let mut tx = state.db.begin().await?;
    let level = match stored_level(&mut tx, item, location).await? {
        None => return Ok(Some(not_stocked(item, location))),
        Some(None) => return Ok(None),
        Some(Some(level)) => level,
    };
    let (level_id, stocked, reserved, _) = level;
    if stocked - reserved < new.quantity {
        return Ok(Some(not_enough(item, location)));
    }
    let id = new_id("resitem");
    sqlx::query(
        "insert into reservation_item (id, line_item_id, allow_backorder, location_id, quantity, \
           raw_quantity, description, metadata, inventory_item_id, created_at, updated_at) \
         values ($1, $2, false, $3, $4, $5, $6, $7, $8, $9, $9)",
    )
    .bind(&id)
    .bind(&new.line_item_id)
    .bind(location)
    .bind(new.quantity)
    .bind(raw(new.quantity))
    .bind(&new.description)
    .bind(new.metadata.clone().map(Value::Object))
    .bind(item)
    .bind(crate::admin::writes::now())
    .execute(&mut *tx)
    .await?;
    let mut published = Published::new();
    published.module(
        "inventory.reservation-item.created",
        SOURCE,
        "reservation_item",
        "created",
        &id,
    );
    if !move_reserved(&mut tx, &level_id, reserved, new.quantity, &mut published).await? {
        return Ok(None);
    }
    tx.commit().await?;
    published.workflow("reservation-item.created", &id);
    published
        .emit(events, &format!("reservation {id} created"))
        .await;
    Ok(Some(answer(state, parts, &id, &node).await))
}

// ---------------------------------------------------------------------------------------------
// Update and delete

/// `/admin/reservations/:id`: the read as before, the update and the deletion here.
// ported: GET, POST, DELETE
pub async fn reservation(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::reservations::retrieve(State(state), Path(id), req).await;
    }
    if !is_id(&id) || (method != Method::POST && method != Method::DELETE) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(state, req, "reservation", |s, p, b| async move {
        if method == Method::POST {
            update(&s, &p, &b, &id).await
        } else {
            delete(&s, &p, &b, &id).await
        }
    })
    .await
}

#[derive(Debug, PartialEq, Default)]
struct Update {
    location_id: Option<String>,
    quantity: Option<i64>,
    description: Option<Option<String>>,
    metadata: Option<Option<Map<String, Value>>>,
}

fn update_body(body: &Map<String, Value>) -> Option<Update> {
    const KEYS: [&str; 4] = ["location_id", "quantity", "description", "metadata"];
    if !body.keys().all(|k| KEYS.contains(&k.as_str())) {
        return None;
    }
    let mut out = Update::default();
    if let Some(v) = body.get("location_id") {
        out.location_id = Some(text(v).flatten()?);
    }
    if let Some(v) = body.get("quantity") {
        out.quantity = Some(quantity(v).filter(|q| *q >= 1)?);
    }
    if let Some(v) = body.get("description") {
        out.description = Some(text(v)?);
    }
    if let Some(v) = body.get("metadata") {
        let m = metadata(v)?;
        if m.as_ref().is_some_and(Map::is_empty) {
            return None;
        }
        out.metadata = Some(m);
    }
    Some(out)
}

async fn update(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    if !matches!(state.locking, Locking::Memory) {
        return Ok(None);
    }
    let Some((events, node)) = prelude(state, parts, RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    if !checked(&node) {
        return Ok(None);
    }
    let Some(new) = object_body(parts, body).and_then(|b| update_body(&b)) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row = sqlx::query(
        "select inventory_item_id, location_id, quantity::text as q, raw_quantity, \
           description, metadata, allow_backorder \
         from reservation_item where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(Some(crate::admin::writes::error(
            400,
            "invalid_data",
            format!("Reservation item with id {id} not found"),
        )));
    };
    let item: String = row.get("inventory_item_id");
    let old_location: String = row.get("location_id");
    let Some(old_quantity) = row.get::<String, _>("q").parse::<i64>().ok() else {
        return Ok(None);
    };
    if row.get::<Value, _>("raw_quantity") != raw(old_quantity)
        || row.get::<bool, _>("allow_backorder")
    {
        return Ok(None);
    }
    let stored_description: Option<String> = row.get("description");
    let stored_metadata: Option<Value> = row.get("metadata");

    let moves = new
        .location_id
        .as_ref()
        .is_some_and(|l| *l != old_location);
    let location = new.location_id.clone().unwrap_or(old_location.clone());
    // `ensureInventoryLevels` at the reservation's (new) location, for the increase only.
    let increase = new.quantity.map_or(0, |q| (q - old_quantity).max(0));
    let level = match stored_level(&mut tx, &item, &location).await? {
        None => return Ok(Some(not_stocked(&item, &location))),
        Some(None) => return Ok(None),
        Some(Some(level)) => level,
    };
    if level.1 - level.2 < increase {
        return Ok(Some(not_enough(&item, &location)));
    }
    let mut published = Published::new();

    let quantity = new.quantity.unwrap_or(old_quantity);
    let description = new
        .description
        .clone()
        .unwrap_or(stored_description.clone());
    let metadata = match &new.metadata {
        None => stored_metadata.clone(),
        Some(None) => None,
        Some(Some(m)) => {
            match crate::admin::writes::updated_metadata(stored_metadata.clone(), &Some(m.clone()))
            {
                Some(Some(v)) => Some(v),
                _ => return Ok(None),
            }
        }
    };
    let stored_metadata_value = stored_metadata.clone().filter(|v| !v.is_null());
    if location != old_location
        || quantity != old_quantity
        || description != stored_description
        || metadata.clone().filter(|v| !v.is_null()) != stored_metadata_value
    {
        sqlx::query(
            "update reservation_item set location_id = $2, quantity = $3, raw_quantity = $4, \
               description = $5, metadata = $6, updated_at = $7 where id = $1",
        )
        .bind(id)
        .bind(&location)
        .bind(quantity)
        .bind(raw(quantity))
        .bind(&description)
        .bind(&metadata)
        .bind(crate::admin::writes::now())
        .execute(&mut *tx)
        .await?;
        published.module(
            "inventory.reservation-item.updated",
            SOURCE,
            "reservation_item",
            "updated",
            id,
        );
    }
    if moves {
        let old_level = match stored_level(&mut tx, &item, &old_location).await? {
            Some(Some(level)) => level,
            _ => return Ok(None),
        };
        if !move_reserved(&mut tx, &old_level.0, old_level.2, -old_quantity, &mut published)
            .await?
            || !move_reserved(&mut tx, &level.0, level.2, quantity, &mut published).await?
        {
            return Ok(None);
        }
    } else if !move_reserved(
        &mut tx,
        &level.0,
        level.2,
        quantity - old_quantity,
        &mut published,
    )
    .await?
    {
        return Ok(None);
    }
    tx.commit().await?;
    published.workflow("reservation-item.updated", id);
    published
        .emit(events, &format!("reservation {id} updated"))
        .await;
    Ok(Some(answer(state, parts, id, &node).await))
}

async fn delete(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    if !matches!(state.locking, Locking::Memory) {
        return Ok(None);
    }
    let Some(events) = bare_prelude(state, parts, body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row = sqlx::query(
        "select inventory_item_id, location_id, quantity::text as q from reservation_item \
         where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let mut published = Published::new();
    if let Some(row) = row {
        let item: String = row.get("inventory_item_id");
        let location: String = row.get("location_id");
        let Some(q) = row.get::<String, _>("q").parse::<i64>().ok() else {
            return Ok(None);
        };
        let Some(Some(level)) = stored_level(&mut tx, &item, &location).await? else {
            return Ok(None);
        };
        let at = crate::admin::writes::now();
        sqlx::query("update reservation_item set deleted_at = $2, updated_at = $2 where id = $1")
            .bind(id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        published.module(
            "inventory.reservation-item.deleted",
            SOURCE,
            "reservation_item",
            "deleted",
            id,
        );
        if !move_reserved(&mut tx, &level.0, level.2, -q, &mut published).await? {
            return Ok(None);
        }
    }
    tx.commit().await?;
    published.workflow("reservation-item.deleted", id);
    published
        .emit(events, &format!("reservation {id} deleted"))
        .await;
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "id": id, "object": "reservation", "deleted": true }),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies() {
        let b = json!({"inventory_item_id": "i", "location_id": "l", "quantity": 3,
                       "line_item_id": null, "metadata": {"a": 1}});
        let r = create_body(b.as_object().unwrap()).unwrap();
        assert_eq!(r.quantity, 3);
        assert_eq!(r.line_item_id, None);
        let b = json!({"inventory_item_id": "i", "location_id": "l", "quantity": 0});
        assert!(create_body(b.as_object().unwrap()).is_none());
        let b = json!({"inventory_item_id": "i", "location_id": "l", "quantity": 1.5});
        assert!(create_body(b.as_object().unwrap()).is_none());
        let b = json!({"inventory_item_id": "i", "location_id": "l", "quantity": 1,
                       "allow_backorder": true});
        assert!(create_body(b.as_object().unwrap()).is_none());
        let u = update_body(json!({"description": null}).as_object().unwrap()).unwrap();
        assert_eq!(u.description, Some(None));
        assert!(update_body(json!({"metadata": {}}).as_object().unwrap()).is_none());
        assert!(update_body(json!({"location_id": null}).as_object().unwrap()).is_none());
    }
}
