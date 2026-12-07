//! The writes of property labels and view configurations with the `view_configurations` feature
//! flag on (the flag comes from [`crate::config`]; with it off, [`super::settings_reads`] answers
//! the 404). Notes: `rust/research/config.md`.
//!
//! - `POST /admin/property-labels` (`createPropertyLabelsWorkflow`): a `plbl_` row, the event
//!   `settings.property-label.created`, `201 {"property_label"}`.
//! - `POST /admin/property-labels/:id` (`updatePropertyLabelsWorkflow`): `label`, and
//!   `description` (the route passes `description ?? undefined`, so `null` leaves it as it is),
//!   the event `settings.property-label.updated`, `200 {"property_label"}`.
//! - `DELETE /admin/property-labels/:id` (`deletePropertyLabelsWorkflow`): the row deleted (a hard
//!   delete), `settings.property-label.deleted`, `{"id", "object": "property_label", "deleted"}`.
//! - `POST /admin/property-labels/batch` (`batchPropertyLabelsWorkflow`) with exactly one item in
//!   one of `create`, `update` or `delete`: the three run in parallel in Medusa, so with more the
//!   events' order (and the order of new ids made in one millisecond) is Medusa's.
//! - `POST /admin/views/:entity/configurations` (`createViewConfigurationWorkflow`): the route
//!   passes the raw body (not the validated one), so the stored `configuration` is the body's;
//!   `user_id` is the actor, `null` for a system default. With `set_active` the user preference
//!   `active_view.<entity>` is set to the new view. Events `settings.view-configuration.created`,
//!   then `settings.user-preference.<created|updated>`. The answer is `200
//!   {"view_configuration"}` read with the route's fields.
//! - `DELETE /admin/views/:entity/configurations/:id`: `404 View configuration with id: <id> not
//!   found`, or the row deleted (a hard delete) with `settings.view-configuration.deleted` and
//!   `{"id", "object": "view_configuration", "deleted": true}`.
//!
//! - `POST /admin/views/:entity/configurations/active`: the user preference
//!   `active_view.<entity>`, see [`view_set_active`].
//!
//! Left to Medusa: every validation error (400) and refusal (another user's view, a second system
//! default, a duplicate label, a missing view to set active), view updates, and any body this
//! port would not store byte for byte (a number JavaScript prints differently, a NUL, a
//! `__proto__` key).

use super::writes::{self, Published};
use crate::Shared;
use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

type Answer = Result<Option<Response>, sqlx::Error>;

const LABEL_ONE: &str = "admin/property-labels#retrieveTransformQueryConfig";
const VIEW_ONE: &str = "admin/views/[entity]/configurations#retrieveViewConfiguration";

const LABEL_CREATED: &str = "settings.property-label.created";
const LABEL_UPDATED: &str = "settings.property-label.updated";
const LABEL_DELETED: &str = "settings.property-label.deleted";
const VIEW_CREATED: &str = "settings.view-configuration.created";
const VIEW_DELETED: &str = "settings.view-configuration.deleted";
const PREFERENCE_CREATED: &str = "settings.user-preference.created";
const PREFERENCE_UPDATED: &str = "settings.user-preference.updated";

fn label_event(action: &'static str) -> (&'static str, &'static str, &'static str) {
    ("settings", "property_label", action)
}

fn view_event(action: &'static str) -> (&'static str, &'static str, &'static str) {
    ("settings", "view_configuration", action)
}

fn preference_event(action: &'static str) -> (&'static str, &'static str, &'static str) {
    ("settings", "user_preference", action)
}

/// A path segment of plain characters.
fn plain(s: &str) -> Option<&str> {
    let ok = !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    ok.then_some(s)
}

/// The writes of the views and property labels routes with the flag on.
pub async fn write(state: &Shared, parts: &Parts, body: &Bytes) -> Answer {
    let (state, parts, body) = (state, parts, body);
    let path = parts.uri.path().to_owned();
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (&parts.method, segments.as_slice()) {
        (&Method::POST, ["admin", "property-labels"]) => label_create(state, parts, body).await,
        (&Method::POST, ["admin", "property-labels", "batch"]) => {
            label_batch(state, parts, body).await
        }
        (&Method::POST, ["admin", "property-labels", id]) => match plain(id) {
            Some(id) => label_update(state, parts, body, id).await,
            None => Ok(None),
        },
        (&Method::DELETE, ["admin", "property-labels", id]) if *id != "batch" => match plain(id) {
            Some(id) => label_delete(state, parts, body, id).await,
            None => Ok(None),
        },
        (&Method::POST, ["admin", "views", entity, "configurations"]) => match plain(entity) {
            Some(entity) => view_create(state, parts, body, entity).await,
            None => Ok(None),
        },
        (&Method::POST, ["admin", "views", entity, "configurations", "active"]) => {
            match plain(entity) {
                Some(entity) => view_set_active(state, parts, body, entity).await,
                None => Ok(None),
            }
        }
        (&Method::DELETE, ["admin", "views", entity, "configurations", id]) if *id != "active" => {
            match (plain(entity), plain(id)) {
                (Some(entity), Some(id)) => view_delete(state, parts, body, entity, id).await,
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

/// A string zod's `z.string().min(1)` takes and Postgres stores.
fn non_empty(v: &Value) -> Option<String> {
    writes::string(v).filter(|s| !s.is_empty())
}

/// `z.string().nullish()` as the label routes use it (`description ?? undefined`): `None` when
/// absent or `null` (nothing is written), `Some` for a string.
fn description(v: Option<&Value>) -> Option<Option<String>> {
    match v {
        None | Some(Value::Null) => Some(None),
        Some(v) => writes::string(v).map(Some),
    }
}

/// `AdminCreatePropertyLabel` (strict at the top): `(entity, property, label, description)`.
fn create_item(body: &Map<String, Value>) -> Option<(String, String, String, Option<String>)> {
    if !body
        .keys()
        .all(|k| matches!(k.as_str(), "entity" | "property" | "label" | "description"))
    {
        return None;
    }
    Some((
        non_empty(body.get("entity")?)?,
        non_empty(body.get("property")?)?,
        non_empty(body.get("label")?)?,
        description(body.get("description"))?,
    ))
}

/// `AdminUpdatePropertyLabel`: `(label, description)`, each `None` when nothing is written.
fn update_item(
    body: &Map<String, Value>,
    with_id: bool,
) -> Option<(Option<String>, Option<String>)> {
    let known = |k: &str| matches!(k, "label" | "description") || (with_id && k == "id");
    if !body.keys().all(|k| known(k)) {
        return None;
    }
    let label = match body.get("label") {
        None => None,
        Some(v) => Some(non_empty(v)?),
    };
    Some((label, description(body.get("description"))?))
}

/// Inserts a label in the transaction; `None` when one of that entity and property lives already
/// (the unique index: Medusa's error).
async fn insert_label(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    (entity, property, label, description): &(String, String, String, Option<String>),
) -> Result<Option<String>, sqlx::Error> {
    let taken: bool = sqlx::query_scalar(
        "select exists (select 1 from property_label where deleted_at is null \
         and entity = $1 and property = $2)",
    )
    .bind(entity)
    .bind(property)
    .fetch_one(&mut **tx)
    .await?;
    if taken {
        return Ok(None);
    }
    let id = crate::store::new_id("plbl");
    sqlx::query(
        "insert into property_label (id, entity, property, label, description, created_at, \
         updated_at) values ($1, $2, $3, $4, $5, $6, $6)",
    )
    .bind(&id)
    .bind(entity)
    .bind(property)
    .bind(label)
    .bind(description)
    .bind(writes::now())
    .execute(&mut **tx)
    .await?;
    Ok(Some(id))
}

/// Updates a live label in the transaction. `None` when it does not exist, or when nothing would
/// change (whether MikroORM then writes and the module publishes is not checked here).
async fn update_label(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    (label, description): &(Option<String>, Option<String>),
) -> Result<Option<()>, sqlx::Error> {
    let current: Option<(String, Option<String>)> = sqlx::query_as(
        "select label, description from property_label where deleted_at is null and id = $1 \
         for update",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((old_label, old_description)) = current else {
        return Ok(None);
    };
    let new_label = label.clone().unwrap_or_else(|| old_label.clone());
    let new_description = description.clone().or_else(|| old_description.clone());
    if new_label == old_label && new_description == old_description {
        return Ok(None);
    }
    sqlx::query(
        "update property_label set label = $2, description = $3, updated_at = $4 where id = $1",
    )
    .bind(id)
    .bind(&new_label)
    .bind(&new_description)
    .bind(writes::now())
    .execute(&mut **tx)
    .await?;
    Ok(Some(()))
}

/// Deletes a live label in the transaction; `None` when there is none.
async fn delete_label(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
) -> Result<Option<()>, sqlx::Error> {
    let deleted = sqlx::query("delete from property_label where deleted_at is null and id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    Ok((deleted == 1).then_some(()))
}

/// The labels read back with the route's fields, in `id` order.
async fn read_labels(
    state: &Shared,
    ids: &[String],
    node: &crate::fields::Node,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    let mut sorted = ids.to_vec();
    sorted.sort();
    crate::graph::Graph::new(&state.db, "settings")
        .fetch("PropertyLabel", &sorted, node)
        .await
}

/// After the commit nothing can go to Medusa: Medusa's own `GET` of the label reads the same row.
async fn label_answer(
    state: &Shared,
    parts: &Parts,
    id: &str,
    status: StatusCode,
    node: &crate::fields::Node,
) -> Response {
    if let Ok(Some(mut rows)) = read_labels(state, &[id.to_owned()], node).await
        && let Some(row) = rows.pop()
        && let Some(res) = crate::store::reply(status, json!({ "property_label": row }))
    {
        return res;
    }
    let mut get = Request::new(Body::empty());
    *get.uri_mut() = format!(
        "/admin/property-labels/{id}{}",
        parts
            .uri
            .query()
            .map(|q| format!("?{q}"))
            .unwrap_or_default()
    )
    .parse()
    .expect("uri");
    *get.headers_mut() = parts.headers.clone();
    get.headers_mut().remove(axum::http::header::CONTENT_TYPE);
    get.headers_mut().remove(axum::http::header::CONTENT_LENGTH);
    let mut res = state.upstream.forward(get).await;
    *res.status_mut() = status;
    res
}

async fn label_create(state: &Shared, parts: &Parts, body: &Bytes) -> Answer {
    let Some(item) = writes::object_body(parts, body).and_then(|b| create_item(&b)) else {
        return Ok(None);
    };
    let Some(pre) = writes::prelude(state, parts, LABEL_ONE).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let Some(id) = insert_label(&mut tx, &item).await? else {
        return Ok(None);
    };
    tx.commit().await?;
    let mut published = Published::new();
    published.module(LABEL_CREATED, label_event("created"), &id);
    published
        .publish(pre.events, "property label created")
        .await;
    Ok(Some(
        label_answer(state, parts, &id, StatusCode::CREATED, &pre.node).await,
    ))
}

async fn label_update(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(item) = writes::object_body(parts, body).and_then(|b| update_item(&b, false)) else {
        return Ok(None);
    };
    let Some(pre) = writes::prelude(state, parts, LABEL_ONE).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    if update_label(&mut tx, id, &item).await?.is_none() {
        return Ok(None);
    }
    tx.commit().await?;
    let mut published = Published::new();
    published.module(LABEL_UPDATED, label_event("updated"), id);
    published
        .publish(pre.events, "property label updated")
        .await;
    Ok(Some(
        label_answer(state, parts, id, StatusCode::OK, &pre.node).await,
    ))
}

async fn label_delete(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(events) = writes::delete_prelude(state, parts, body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    if delete_label(&mut tx, id).await?.is_none() {
        return Ok(None);
    }
    tx.commit().await?;
    let mut published = Published::new();
    published.module(LABEL_DELETED, label_event("deleted"), id);
    published.publish(events, "property label deleted").await;
    Ok(crate::store::reply(
        StatusCode::OK,
        json!({ "id": id, "object": "property_label", "deleted": true }),
    ))
}

/// One batch operation this port takes.
enum Batch {
    Create((String, String, String, Option<String>)),
    Update(String, (Option<String>, Option<String>)),
    Delete(String),
}

/// `AdminBatchPropertyLabels` with exactly one item in exactly one of its lists (empty lists are
/// skipped by the workflow's `when`s).
fn batch_body(body: &Map<String, Value>) -> Option<Batch> {
    if !body
        .keys()
        .all(|k| matches!(k.as_str(), "create" | "update" | "delete"))
    {
        return None;
    }
    let list = |key: &str| -> Option<&Vec<Value>> {
        match body.get(key) {
            None => Some(&EMPTY),
            Some(v) => v.as_array(),
        }
    };
    static EMPTY: Vec<Value> = Vec::new();
    let (create, update, delete) = (list("create")?, list("update")?, list("delete")?);
    match (create.as_slice(), update.as_slice(), delete.as_slice()) {
        ([item], [], []) => Some(Batch::Create(create_item(item.as_object()?)?)),
        ([], [item], []) => {
            let item = item.as_object()?;
            let id = non_empty(item.get("id")?)?;
            plain(&id)?;
            Some(Batch::Update(id, update_item(item, true)?))
        }
        ([], [], [id]) => {
            let id = writes::string(id)?;
            plain(&id)?;
            Some(Batch::Delete(id))
        }
        _ => None,
    }
}

async fn label_batch(state: &Shared, parts: &Parts, body: &Bytes) -> Answer {
    let Some(batch) = writes::object_body(parts, body).and_then(|b| batch_body(&b)) else {
        return Ok(None);
    };
    let Some(pre) = writes::prelude(state, parts, LABEL_ONE).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let mut published = Published::new();
    let (created, updated, deleted) = match &batch {
        Batch::Create(item) => {
            let Some(id) = insert_label(&mut tx, item).await? else {
                return Ok(None);
            };
            published.module(LABEL_CREATED, label_event("created"), &id);
            (vec![id], vec![], vec![])
        }
        Batch::Update(id, item) => {
            if update_label(&mut tx, id, item).await?.is_none() {
                return Ok(None);
            }
            published.module(LABEL_UPDATED, label_event("updated"), id);
            (vec![], vec![id.clone()], vec![])
        }
        Batch::Delete(id) => {
            if delete_label(&mut tx, id).await?.is_none() {
                return Ok(None);
            }
            published.module(LABEL_DELETED, label_event("deleted"), id);
            (vec![], vec![], vec![id.clone()])
        }
    };
    tx.commit().await?;
    published.publish(pre.events, "property labels batch").await;
    let ids: Vec<String> = created.iter().chain(&updated).cloned().collect();
    let rows = match read_labels(state, &ids, &pre.node).await {
        Ok(Some(rows)) => rows,
        // Written already, and Medusa has no route that reads these back the same way.
        _ => Vec::new(),
    };
    let of = |want: &[String]| -> Vec<Value> {
        rows.iter()
            .filter(|r| {
                r.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| want.iter().any(|w| w == id))
            })
            .cloned()
            .collect()
    };
    let deleted: Vec<Value> = deleted
        .iter()
        .map(|id| json!({ "id": id, "object": "property_label", "deleted": true }))
        .collect();
    let body = json!({ "created": of(&created), "updated": of(&updated), "deleted": deleted });
    Ok(Some(crate::medusa_http::json(StatusCode::OK, &body)))
}

/// A JSON value Postgres's `jsonb` and JavaScript keep as this port writes it: no NUL in a
/// string or key, no `__proto__` key, and only integers JavaScript holds exactly.
fn storable(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(_) => true,
        Value::Number(n) => n
            .as_i64()
            .is_some_and(|i| i.unsigned_abs() <= (1 << 53) && n.to_string() == i.to_string()),
        Value::String(s) => !s.contains('\0'),
        Value::Array(a) => a.iter().all(storable),
        Value::Object(m) => m
            .iter()
            .all(|(k, v)| !k.contains('\0') && k != "__proto__" && storable(v)),
    }
}

fn strings(v: &Value) -> bool {
    v.as_array()
        .is_some_and(|a| a.iter().all(|s| writes::string(s).is_some()))
}

/// `AdminCreateViewConfiguration`, strict at the top: `(name, is_system_default, set_active)`.
/// The configuration is stored raw, so it must also be [`storable`].
fn view_body(body: &Map<String, Value>) -> Option<(Option<String>, bool, bool)> {
    if !body.keys().all(|k| {
        matches!(
            k.as_str(),
            "name" | "is_system_default" | "set_active" | "configuration"
        )
    }) {
        return None;
    }
    let name = match body.get("name") {
        None => None,
        Some(v) => Some(writes::string(v)?),
    };
    let flag = |key: &str| match body.get(key) {
        None => Some(false),
        Some(v) => v.as_bool(),
    };
    let (system, set_active) = (flag("is_system_default")?, flag("set_active")?);
    let c = body.get("configuration")?.as_object()?;
    let ok = strings(c.get("visible_columns")?)
        && strings(c.get("column_order")?)
        && c.get("column_widths").is_none_or(|w| {
            w.as_object()
                .is_some_and(|m| m.values().all(Value::is_number))
        })
        && c.get("filters").is_none_or(Value::is_object)
        && c.get("sorting").is_none_or(|s| {
            s.is_null()
                || s.as_object().is_some_and(|m| {
                    m.get("id").and_then(writes::string).is_some()
                        && m.get("desc").is_some_and(Value::is_boolean)
                })
        })
        && c.get("search").is_none_or(|s| writes::string(s).is_some())
        && storable(&Value::Object(c.clone()));
    // The route's own check: a name unless it is a system default (Medusa's 400).
    let named = system || name.as_deref().is_some_and(|n| !n.is_empty());
    (ok && named).then_some((name, system, set_active))
}

async fn view_create(state: &Shared, parts: &Parts, body: &Bytes, entity: &str) -> Answer {
    let Some(raw) = writes::object_body(parts, body) else {
        return Ok(None);
    };
    let Some((name, system, set_active)) = view_body(&raw) else {
        return Ok(None);
    };
    let Some(pre) = writes::prelude(state, parts, VIEW_ONE).await else {
        return Ok(None);
    };
    let configuration = raw.get("configuration").cloned().unwrap_or(Value::Null);
    let user = (!system).then_some(pre.actor.as_str());
    let now = writes::now();
    let mut tx = state.db.begin().await?;
    if system {
        let taken: bool = sqlx::query_scalar(
            "select exists (select 1 from view_configuration where deleted_at is null \
             and entity = $1 and is_system_default = true)",
        )
        .bind(entity)
        .fetch_one(&mut *tx)
        .await?;
        if taken {
            return Ok(None);
        }
    }
    let id = crate::store::new_id("vconf");
    sqlx::query(
        "insert into view_configuration (id, entity, name, user_id, is_system_default, \
         configuration, created_at, updated_at) values ($1, $2, $3, $4, $5, $6::jsonb, $7, $7)",
    )
    .bind(&id)
    .bind(entity)
    .bind(&name)
    .bind(user)
    .bind(system)
    .bind(configuration.to_string())
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let mut published = Published::new();
    published.module(VIEW_CREATED, view_event("created"), &id);
    if set_active && let Some(user) = user {
        // `setActiveViewConfiguration`: the preference `active_view.<entity>` names the view.
        let key = format!("active_view.{entity}");
        let value = json!({ "viewConfigurationId": id }).to_string();
        let existing: Option<String> = sqlx::query_scalar(
            "select id from user_preference where deleted_at is null and user_id = $1 \
             and key = $2 order by id asc limit 1",
        )
        .bind(user)
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
        match existing {
            Some(pref) => {
                sqlx::query(
                    "update user_preference set value = $2::jsonb, updated_at = $3 where id = $1",
                )
                .bind(&pref)
                .bind(&value)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                published.module(PREFERENCE_UPDATED, preference_event("updated"), &pref);
            }
            None => {
                let pref = crate::store::new_id("usrpref");
                sqlx::query(
                    "insert into user_preference (id, user_id, key, value, created_at, \
                     updated_at) values ($1, $2, $3, $4::jsonb, $5, $5)",
                )
                .bind(&pref)
                .bind(user)
                .bind(&key)
                .bind(&value)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                published.module(PREFERENCE_CREATED, preference_event("created"), &pref);
            }
        }
    }
    tx.commit().await?;
    published
        .publish(pre.events, "view configuration created")
        .await;
    let read = crate::graph::Graph::new(&state.db, "settings")
        .fetch("ViewConfiguration", std::slice::from_ref(&id), &pre.node)
        .await;
    if let Ok(Some(mut rows)) = read
        && let Some(row) = rows.pop()
        && let Some(res) = crate::store::reply(StatusCode::OK, json!({ "view_configuration": row }))
    {
        return Ok(Some(res));
    }
    // Written already: Medusa's GET of the view reads the same row.
    let mut get = Request::new(Body::empty());
    *get.uri_mut() = format!(
        "/admin/views/{entity}/configurations/{id}{}",
        parts
            .uri
            .query()
            .map(|q| format!("?{q}"))
            .unwrap_or_default()
    )
    .parse()
    .expect("uri");
    *get.headers_mut() = parts.headers.clone();
    get.headers_mut().remove(axum::http::header::CONTENT_TYPE);
    get.headers_mut().remove(axum::http::header::CONTENT_LENGTH);
    Ok(Some(state.upstream.forward(get).await))
}

/// `POST /admin/views/:entity/configurations/active` (`active/route.js`). Its static path is
/// registered before the `:id` routes (`RoutesSorter`: static before params), so only its own
/// middlewares run: `AdminSetActiveViewConfiguration` (strict, `view_configuration_id` a string
/// or `null`), no query validator. `null` is `clearActiveViewConfiguration`, an id
/// `setActiveViewConfiguration`, which first retrieves the view: one of this entity, the user's
/// or a system default. Both end in `setUserPreference(user, "active_view.<entity>",
/// {viewConfigurationId})`: the user's first preference of that key (`id` order) updated, or one
/// created, with `settings.user-preference.<updated|created>`; the module is called outside any
/// workflow, so the event has no group. The same value writes and publishes nothing. The answer
/// is `{"success": true}`.
///
/// Left to Medusa: a missing view, one of another entity or user (their errors), and bodies zod
/// refuses.
async fn view_set_active(state: &Shared, parts: &Parts, body: &Bytes, entity: &str) -> Answer {
    let Some(raw) = writes::object_body(parts, body) else {
        return Ok(None);
    };
    if raw.len() != 1 {
        return Ok(None);
    }
    let wanted = match raw.get("view_configuration_id") {
        Some(Value::Null) => None,
        Some(v) => match writes::string(v).filter(|s| !s.is_empty()) {
            Some(id) => Some(id),
            None => return Ok(None),
        },
        None => return Ok(None),
    };
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    if parts
        .headers
        .contains_key(axum::http::header::COOKIE)
    {
        return Ok(None);
    }
    let Some(user) = super::admin_user(state, &parts.headers).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    if let Some(id) = &wanted {
        let view: Option<(String, Option<String>)> = sqlx::query_as(
            "select entity, user_id from view_configuration where deleted_at is null and id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        match view {
            Some((e, owner))
                if e == entity && owner.as_ref().is_none_or(|o| *o == user.actor_id) => {}
            _ => return Ok(None),
        }
    }
    let key = format!("active_view.{entity}");
    let value = json!({ "viewConfigurationId": wanted });
    let existing: Option<(String, Value)> = sqlx::query_as(
        "select id, value from user_preference where deleted_at is null and user_id = $1 \
         and key = $2 order by id asc limit 1 for update",
    )
    .bind(&user.actor_id)
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?;
    let now = writes::now();
    let event = match existing {
        Some((_, stored)) if stored == value => None,
        Some((pref, _)) => {
            sqlx::query("update user_preference set value = $2::jsonb, updated_at = $3 where id = $1")
                .bind(&pref)
                .bind(value.to_string())
                .bind(now)
                .execute(&mut *tx)
                .await?;
            Some((PREFERENCE_UPDATED, "updated", pref))
        }
        None => {
            let pref = crate::store::new_id("usrpref");
            sqlx::query(
                "insert into user_preference (id, user_id, key, value, created_at, updated_at) \
                 values ($1, $2, $3, $4::jsonb, $5, $5)",
            )
            .bind(&pref)
            .bind(&user.actor_id)
            .bind(&key)
            .bind(value.to_string())
            .bind(now)
            .execute(&mut *tx)
            .await?;
            Some((PREFERENCE_CREATED, "created", pref))
        }
    };
    tx.commit().await?;
    if let Some((name, action, pref)) = event {
        let mut event = crate::store::payment_collections::module_event(
            name,
            &pref,
            preference_event(action),
            "",
        );
        event.metadata.remove("eventGroupId");
        if let Err(err) = events.emit(vec![event]).await {
            eprintln!("rustdusa: active view set, but its event was not published: {err}");
        }
    }
    Ok(crate::store::reply(StatusCode::OK, json!({ "success": true })))
}

async fn view_delete(
    state: &Shared,
    parts: &Parts,
    body: &Bytes,
    entity: &str,
    id: &str,
) -> Answer {
    let Some(events) = writes::delete_prelude(state, parts, body).await else {
        return Ok(None);
    };
    let Some(user) = super::admin_user(state, &parts.headers).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let found: Option<Option<String>> = sqlx::query_scalar(
        "select user_id from view_configuration where deleted_at is null and id = $1 \
         and entity = $2 for update",
    )
    .bind(id)
    .bind(entity)
    .fetch_optional(&mut *tx)
    .await?;
    let owner = match found {
        None => {
            return Ok(Some(crate::medusa_http::not_found(format!(
                "View configuration with id: {id} not found"
            ))));
        }
        Some(owner) => owner,
    };
    if owner.is_some_and(|o| o != user.actor_id) {
        // Medusa's 400 `You can only delete your own view configurations`.
        return Ok(None);
    }
    sqlx::query("delete from view_configuration where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    // The route calls the module itself, outside any workflow: the event has no group.
    let mut event = crate::store::payment_collections::module_event(
        VIEW_DELETED,
        id,
        view_event("deleted"),
        "",
    );
    event.metadata.remove("eventGroupId");
    if let Err(err) = events.emit(vec![event]).await {
        eprintln!("rustdusa: view configuration deleted, but its event was not published: {err}");
    }
    Ok(crate::store::reply(
        StatusCode::OK,
        json!({ "id": id, "object": "view_configuration", "deleted": true }),
    ))
}

#[cfg(test)]
mod tests {
    use super::{batch_body, storable, view_body};
    use serde_json::json;

    #[test]
    fn bodies() {
        let ok = json!({"name": "Mine", "configuration": {"visible_columns": ["id"],
            "column_order": ["id"], "column_widths": {"id": 120}}});
        assert_eq!(
            view_body(ok.as_object().unwrap()),
            Some((Some("Mine".to_owned()), false, false))
        );
        let unnamed = json!({"configuration": {"visible_columns": [], "column_order": []}});
        assert_eq!(view_body(unnamed.as_object().unwrap()), None);
        assert!(!storable(&json!({"w": 1.5})));
        assert!(!storable(&json!({"__proto__": 1})));
        assert!(
            batch_body(
                json!({"create": [], "delete": ["plbl_1"]})
                    .as_object()
                    .unwrap()
            )
            .is_some()
        );
        assert!(batch_body(json!({"delete": ["a", "b"]}).as_object().unwrap()).is_none());
    }
}
