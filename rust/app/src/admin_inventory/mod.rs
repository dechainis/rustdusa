//! Admin API writes of inventory and stock locations, and the reservation and service zone reads,
//! as Medusa 2.23 answers them (`@medusajs/medusa/dist/api/admin/{inventory-items,
//! stock-locations,reservations,fulfillment-sets}`, the workflows of
//! `@medusajs/core-flows/{inventory,stock-location}` and the inventory and stock location
//! modules). Notes: `rust/research/admin-inventory.md`.
//!
//! - [`items`]: `POST /admin/inventory-items` (with at most one location level),
//!   `POST /admin/inventory-items/:id`, `DELETE /admin/inventory-items/:id`;
//! - [`levels`]: `POST /admin/inventory-items/:id/location-levels`, and `POST` / `DELETE` on
//!   `.../location-levels/:location_id`;
//! - [`locations`]: `POST /admin/stock-locations`;
//! - [`reservations`]: `GET /admin/reservations` and `/:id`;
//! - [`service_zones`]: `GET /admin/fulfillment-sets/:id/service-zones/:zone_id`;
//! - [`location_writes`]: `POST` / `DELETE /admin/stock-locations/:id`, its sales channel,
//!   fulfillment provider and fulfillment set routes, `GET .../inventory-items/:id/location-levels`;
//! - [`reservation_writes`]: `POST /admin/reservations`, `POST` / `DELETE /admin/reservations/:id`
//!   (`rust/research/stock-fulfillment.md`).
//!
//! Who may ask: the common admin check ([`crate::admin::admin_user`]: a plain bearer token of a
//! `user`, no RBAC module), no cookie, and Medusa's bus (`REDIS_URL`) for the writes. Each write
//! is one transaction; its events are published after it commits, in one group, as Medusa
//! releases a workflow's events: the modules' own (`inventory.inventory-level.updated`, written by
//! the ORM's hooks only for rows that changed) and the workflow's (`inventory-level.updated`,
//! always). The answers are read again with the request's `fields`, as the routes'
//! `refetch*` helpers do.
//!
//! Left to Medusa: every batch route; and, on the routes here, every case the workflows refuse or this port has
//! not checked (see each module). This assumes the plain workflows: no hook handlers
//! (`stockLocationsCreated`) and no audit module.

pub mod items;
pub mod level_batches;
pub mod levels;
pub mod location_writes;
pub mod locations;
pub mod reservation_writes;
pub mod reservations;
pub mod service_zones;

use crate::{
    Shared,
    events::{Event, Events},
    fields::Node,
    store::{plain_query, reply, take_fields},
};
use axum::{
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

/// What every write here needs before it looks at the body: Medusa's bus, no cookie, an admin
/// this port recognizes, and a query holding only `fields` (the route's `validateAndTransformQuery`
/// refuses any other key).
async fn prelude<'a>(state: &'a Shared, parts: &Parts, config: &str) -> Option<(&'a Events, Node)> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    let mut q = plain_query(parts.uri.query())?;
    let node = take_fields(&mut q, config);
    if !q.is_empty() {
        return None;
    }
    crate::admin::admin_user(state, &parts.headers).await?;
    Some((events, node))
}

/// A write with no query and no body (the deletions without a query config), from an admin.
async fn bare_prelude<'a>(state: &'a Shared, parts: &Parts, body: &[u8]) -> Option<&'a Events> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) || parts.uri.query().is_some() || !body.is_empty()
    {
        return None;
    }
    crate::admin::admin_user(state, &parts.headers).await?;
    Some(events)
}

/// [`bare_prelude`] for a deletion whose route has no query validator: any query is ignored.
async fn bare_prelude_any_query<'a>(
    state: &'a Shared,
    parts: &Parts,
    body: &[u8],
) -> Option<&'a Events> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) || !body.is_empty() {
        return None;
    }
    crate::admin::admin_user(state, &parts.headers).await?;
    Some(events)
}

/// A JSON object body, when the request says it is JSON.
fn object_body(parts: &Parts, body: &[u8]) -> Option<Map<String, Value>> {
    if !crate::auth_routes::is_json(&parts.headers) {
        return None;
    }
    match serde_json::from_slice(body).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// True when every key of the body is one of `keys`: the validators are strict, and an unknown
/// key is Medusa's 400.
fn only_keys(body: &Map<String, Value>, keys: &[&str]) -> bool {
    body.keys().all(|k| keys.contains(&k.as_str()))
}

/// A `string().nullish()` value as Postgres stores it: a string without NUL, or `null`.
fn text(v: &Value) -> Option<Option<String>> {
    match v {
        Value::Null => Some(None),
        Value::String(s) if !s.contains('\0') => Some(Some(s.clone())),
        _ => None,
    }
}

/// A `number().nullish()` stored in an `integer` column (`model.number()`): only whole numbers in
/// range, so Postgres stores what JavaScript sent (it would round `2.5`).
fn integer(v: &Value) -> Option<Option<i32>> {
    match v {
        Value::Null => Some(None),
        Value::Number(n) => n.as_i64().and_then(|i| i32::try_from(i).ok()).map(Some),
        _ => None,
    }
}

/// A `number().min(0)` quantity of a level: only whole numbers JavaScript holds exactly, whose
/// big number raw value is their decimal digits (`{ "value": "7", "precision": 20 }`).
fn quantity(v: &Value) -> Option<i64> {
    let n = v.as_u64()?;
    (n < 1 << 53).then_some(n as i64)
}

/// A big number's raw column as Medusa writes it.
fn raw(n: i64) -> Value {
    json!({ "value": n.to_string(), "precision": 20 })
}

/// `metadata` of a `record(...).nullish()`: an object JavaScript would store as is, or `null`.
fn metadata(v: &Value) -> Option<Option<Map<String, Value>>> {
    match v {
        Value::Null => Some(None),
        v => crate::store::customer_writes::metadata(v).map(Some),
    }
}

/// The events of one workflow run, sharing its group id.
struct Published {
    group: String,
    events: Vec<Event>,
}

impl Published {
    fn new() -> Published {
        Published {
            group: ulid::Ulid::new().to_string(),
            events: Vec::new(),
        }
    }

    /// A module's own event (`inventory.inventory-level.created`): `object` is the model's name
    /// in snake case.
    fn module(&mut self, name: &'static str, source: &str, object: &str, action: &str, id: &str) {
        let metadata = [
            ("source", source),
            ("object", object),
            ("action", action),
            ("eventGroupId", self.group.as_str()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.into()))
        .collect();
        self.events.push(Event {
            name,
            data: json!({ "id": id }),
            metadata,
            internal: true,
        });
    }

    /// A workflow's event (`inventory-level.created`, `emitEventStep`).
    fn workflow(&mut self, name: &'static str, id: &str) {
        self.events.push(Event {
            name,
            data: json!({ "id": id }),
            metadata: [("eventGroupId".to_owned(), self.group.as_str().into())]
                .into_iter()
                .collect(),
            internal: false,
        });
    }

    async fn emit(self, events: &Events, what: &str) {
        if let Err(err) = events.emit(self.events).await {
            eprintln!("rustdusa: {what}, but its events were not published: {err}");
        }
    }
}

/// `refetchInventoryItem` (the item read as `GET /admin/inventory-items/:id` reads it), written
/// into the answer by `wrap`; `None` when the reader declines.
async fn item_answer(
    state: &Shared,
    id: &str,
    node: &Node,
    wrap: impl FnOnce(Value) -> Value,
) -> Result<Option<Response>, sqlx::Error> {
    let items = crate::admin_catalog::inventory::items(&state.db, &[id.to_owned()], node).await?;
    Ok(items
        .and_then(|mut items| items.pop())
        .and_then(|item| reply(StatusCode::OK, wrap(item))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_as_the_validators_take_them() {
        assert_eq!(quantity(&json!(7)), Some(7));
        assert_eq!(quantity(&json!(0)), Some(0));
        assert_eq!(quantity(&json!(2.5)), None);
        assert_eq!(quantity(&json!(-1)), None);
        assert_eq!(quantity(&json!(9007199254740992u64)), None);
        assert_eq!(quantity(&json!("1")), None);
        assert_eq!(integer(&json!(3)), Some(Some(3)));
        assert_eq!(integer(&json!(null)), Some(None));
        assert_eq!(integer(&json!(2.5)), None);
        assert_eq!(integer(&json!(3_000_000_000u64)), None);
        assert_eq!(text(&json!("a")), Some(Some("a".into())));
        assert_eq!(text(&json!("a\0")), None);
        assert_eq!(text(&json!(1)), None);
        assert_eq!(raw(7)["value"], "7");
        assert_eq!(raw(7)["precision"], 20);
    }
}
