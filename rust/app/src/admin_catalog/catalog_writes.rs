//! Admin API writes of product tags, product types and collections, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/admin/{product-tags,product-types,collections}`, the workflows of
//! `@medusajs/core-flows/product` and the product module). See
//! `rust/research/admin-product-writes.md`.
//!
//! - `POST /admin/<resource>`: `create<...>Workflow`: the product module inserts the row
//!   (`product.product-tag.created`), then the workflow's `product-tag.created`. A collection
//!   without `handle` gets `kebabCase(title)`; its dates are the database's (`now()`, with
//!   microseconds), a tag's and a type's the ORM's (milliseconds);
//! - `POST /admin/<resource>/:id`: `update<...>Workflow` (`product.product-tag.updated`,
//!   `product-tag.updated`); the collection's handle stays as it was when the title changes;
//! - `DELETE /admin/<resource>/:id`: a soft delete (`updated_at` and `deleted_at`),
//!   `product.product-tag.deleted` and `product-tag.deleted`, answered
//!   `{ id, object, deleted: true }` (`object` is `collection` for a collection). The workflows'
//!   `removeRemoteLinkStep` finds no link on these entities in a plain Medusa.
//!
//! The answer of a create or update is the row read again with the request's `fields`, as the
//! reads of [`super::simple_one`] write it.
//!
//! Left to Medusa: a session cookie or any credential other than an admin bearer token; a query
//! other than `fields` (none at all on a delete); `fields` naming a relation; a body with any key
//! or value not listed here (`metadata`, `additional_data`, non-strings, NUL); a value or handle
//! that a live row already has (Medusa's 400), a collection title that is not plain ASCII when the
//! handle comes from it; an id that is not live (Medusa's 404 on an update, its `200` on a delete);
//! an update that changes nothing (Medusa writes no row then); deleting a tag, type or collection
//! that a product uses (the ORM's cascade on the products is not ported). This assumes the plain
//! workflows: no hook handlers (`productTagsCreated`...).

use super::{Simple, asks_for_relations};
use crate::store::{is_id, new_id, plain_query, reply, take_fields};
use crate::{
    Shared, auth_routes,
    events::{Event, Events},
    fields::Node,
    graph::Graph,
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

/// Now, as Medusa writes it: JavaScript dates hold milliseconds.
pub(super) fn now() -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000))
}

/// What every admin catalog write needs before it reads the body: ported routes on, Medusa's
/// bus, no cookie, a JSON body, and an admin user ([`crate::admin::admin_user`]).
pub(super) async fn prelude<'a>(state: &'a Shared, parts: &Parts) -> Option<&'a Events> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    crate::admin::admin_user(state, &parts.headers).await?;
    Some(events)
}

/// A JSON object body, when the request says it is JSON.
pub(super) fn object_body(parts: &Parts, body: &[u8]) -> Option<Map<String, Value>> {
    if !auth_routes::is_json(&parts.headers) {
        return None;
    }
    match serde_json::from_slice(body).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// A string Postgres stores as JavaScript sent it: no NUL.
pub(super) fn string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.contains('\0') => Some(s.clone()),
        _ => None,
    }
}

/// A `nullish` string: `Some(None)` for `null`.
pub(super) fn nullable(v: &Value) -> Option<Option<String>> {
    match v {
        Value::Null => Some(None),
        _ => string(v).map(Some),
    }
}

/// The events of one workflow run: they share its group id. Module events (`internal`) carry
/// their module, object and action; the workflow's only the group.
pub(super) struct Published {
    group: String,
    events: Vec<Event>,
}

impl Published {
    pub(super) fn new() -> Published {
        Published {
            group: ulid::Ulid::new().to_string(),
            events: Vec::new(),
        }
    }

    /// A module's own event (`product.product-tag.created`).
    pub(super) fn module(
        &mut self,
        name: &'static str,
        source: &str,
        object: &str,
        action: &str,
        id: &str,
    ) {
        self.module_data(name, source, object, action, json!(id));
    }

    /// A module event on several rows at once: a link's (`LinkProductSalesChannel.attached`, whose
    /// source is the link's service name). `moduleEventBuilderFactory` writes one event per call,
    /// `{ id }` for one row and `{ id: [...] }` for several, in the order they were created.
    pub(super) fn module_rows(
        &mut self,
        name: &'static str,
        source: &str,
        object: &str,
        action: &str,
        ids: &[String],
    ) {
        match ids {
            [] => {}
            [id] => self.module(name, source, object, action, id),
            _ => self.module_data(name, source, object, action, json!(ids)),
        }
    }

    fn module_data(
        &mut self,
        name: &'static str,
        source: &str,
        object: &str,
        action: &str,
        id: Value,
    ) {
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

    /// A workflow's event (`product-tag.created`).
    pub(super) fn workflow(&mut self, name: &'static str, id: &str) {
        self.events.push(Event {
            name,
            data: json!({ "id": id }),
            metadata: [("eventGroupId".to_owned(), self.group.as_str().into())]
                .into_iter()
                .collect(),
            internal: false,
        });
    }

    pub(super) async fn emit(self, events: &Events, what: &str) {
        if let Err(err) = events.emit(self.events).await {
            eprintln!("rustdusa: {what}, but its events were not published: {err}");
        }
    }
}

/// `kebabCase` of `@medusajs/utils`: a dash between an ASCII lower case letter and an ASCII
/// upper case one (`/([a-z])([A-Z])/g`), runs of white space and underscores to one dash
/// (`/[\s_]+/g`), then `toLowerCase()`. Read for printable ASCII and the Latin letters below
/// U+0250 (where JavaScript's `\s` is the space and U+00A0, and Rust's lower case is
/// JavaScript's): `None` for anything else.
pub(super) fn kebab_case(s: &str) -> Option<String> {
    if !s
        .chars()
        .all(|c| (' '..='~').contains(&c) || ('\u{a0}'..'\u{250}').contains(&c))
    {
        return None;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut split = String::new();
    for (i, c) in chars.iter().enumerate() {
        split.push(*c);
        if c.is_ascii_lowercase() && chars.get(i + 1).is_some_and(|n| n.is_ascii_uppercase()) {
            split.push('-');
        }
    }
    let mut out = String::new();
    let mut in_run = false;
    for c in split.chars() {
        if c == ' ' || c == '\u{a0}' || c == '_' {
            if !in_run {
                out.push('-');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    Some(out.to_lowercase())
}

/// Medusa's answer to a unique index refusing a row (`dbErrorMapper`):
/// `400 <Table name> with <column>: <value>, already exists.`, the value as Postgres writes it in
/// the error's detail and Medusa splits it back. `None` (forward) for a value that split would
/// cut or change: parentheses, commas, white space at its ends, `t` and `f` (written as booleans).
pub(super) fn already_exists(table: &str, column: &str, value: &str) -> Option<Response> {
    if value.contains(['(', ')', ',']) || value.trim() != value || value == "t" || value == "f" {
        return None;
    }
    let mut label = table.replace('_', " ");
    if let Some(first) = label.get(..1) {
        label = first.to_uppercase() + &label[1..];
    }
    Some(crate::validation::invalid(&format!(
        "{label} with {column}: {value}, already exists."
    )))
}

/// Whether Medusa's validators let this request through: its body and query parse with the
/// route's zod schemas without an issue (an answer this port could not judge is not valid).
pub(super) fn validated(
    parts: &Parts,
    body: &Map<String, Value>,
    schema: &'static crate::validation::Object,
    query: &'static crate::validation::Object,
) -> bool {
    use crate::validation::{Outcome, check, check_query};
    matches!(check(body, schema), Outcome::Valid)
        && matches!(check_query(parts.uri.query(), query), Outcome::Valid)
}

/// How a resource names itself in its row, its events and its answers.
pub struct Writable {
    pub read: &'static Simple,
    pub table: &'static str,
    pub prefix: &'static str,
    /// The module event's `object` (`product_tag`).
    pub object: &'static str,
    /// The `object` of a delete's answer (`collection` for a collection).
    pub deleted_object: &'static str,
    /// `product.product-tag.created`, `.updated`, `.deleted`.
    pub module_events: [&'static str; 3],
    /// `product-tag.created`, `.updated`, `.deleted`.
    pub workflow_events: [&'static str; 3],
    pub collection: bool,
    /// The update's 404 when the row is not live: `<this> with id "<id>" not found`.
    pub missing: &'static str,
    /// The zod schemas of the update body and of the query.
    pub update_schema: &'static crate::validation::Object,
    pub query_schema: &'static crate::validation::Object,
}

pub const PRODUCT_TAGS: Writable = Writable {
    read: &super::PRODUCT_TAGS,
    table: "product_tag",
    prefix: "ptag",
    object: "product_tag",
    deleted_object: "product_tag",
    module_events: [
        "product.product-tag.created",
        "product.product-tag.updated",
        "product.product-tag.deleted",
    ],
    workflow_events: [
        "product-tag.created",
        "product-tag.updated",
        "product-tag.deleted",
    ],
    collection: false,
    missing: "Product tag",
    update_schema: &crate::validation::schemas::TAG_UPDATE,
    query_schema: &crate::validation::schemas::Q_TAG,
};

pub const PRODUCT_TYPES: Writable = Writable {
    read: &super::PRODUCT_TYPES,
    table: "product_type",
    prefix: "ptyp",
    object: "product_type",
    deleted_object: "product_type",
    module_events: [
        "product.product-type.created",
        "product.product-type.updated",
        "product.product-type.deleted",
    ],
    workflow_events: [
        "product-type.created",
        "product-type.updated",
        "product-type.deleted",
    ],
    collection: false,
    missing: "Product type",
    update_schema: &crate::validation::schemas::TYPE_UPDATE,
    query_schema: &crate::validation::schemas::Q_TYPE,
};

pub const COLLECTIONS: Writable = Writable {
    read: &super::COLLECTIONS,
    table: "product_collection",
    prefix: "pcol",
    object: "product_collection",
    deleted_object: "collection",
    module_events: [
        "product.product-collection.created",
        "product.product-collection.updated",
        "product.product-collection.deleted",
    ],
    workflow_events: [
        "product-collection.created",
        "product-collection.updated",
        "product-collection.deleted",
    ],
    collection: true,
    missing: "Collection",
    update_schema: &crate::validation::schemas::COLLECTION_UPDATE,
    query_schema: &crate::validation::schemas::Q_COLLECTION,
};

/// The columns a body sets, in the order this module writes them.
#[derive(Default)]
struct Columns {
    /// `value` of a tag or type, `title` of a collection.
    name: Option<String>,
    handle: Option<String>,
    external_id: Option<Option<String>>,
    /// `metadata` of a create (`null` or an object JavaScript stores as is).
    metadata: Option<Map<String, Value>>,
}

/// The body of a create or update: only the keys of the route's validator that are ported.
/// `metadata` only on a create (an update's merge is not ported); a collection's
/// `additional_data` goes to the workflow's hooks, which a plain Medusa does not have.
fn columns(route: &Writable, body: &Map<String, Value>, create: bool) -> Option<Columns> {
    let name_key = if route.collection { "title" } else { "value" };
    let mut c = Columns::default();
    for (k, v) in body {
        match k.as_str() {
            k if k == name_key => c.name = Some(string(v)?),
            "handle" if route.collection => c.handle = Some(string(v)?),
            "external_id" => c.external_id = Some(nullable(v)?),
            "metadata" if create => {
                c.metadata = match v {
                    Value::Null => None,
                    v => Some(crate::store::customer_writes::metadata(v)?),
                }
            }
            "additional_data" if route.collection && (v.is_null() || v.is_object()) => {}
            _ => return None,
        }
    }
    Some(c)
}

/// The answer's tree: the query holds only `fields`, which name no relation. A create may ask
/// for `products` (as its only relation, with no relation under it): the row is new, so it has
/// none, and the reader writes `[]` after the row's columns.
fn answer_node(route: &Writable, parts: &Parts, create: bool) -> Option<Node> {
    let mut q = plain_query(parts.uri.query())?;
    let node = take_fields(&mut q, route.read.one_config);
    if !q.is_empty() {
        return None;
    }
    if create
        && node.children.len() == 1
        && node
            .child("products")
            .is_some_and(|p| p.children.is_empty())
    {
        let own = Node {
            fields: node.fields.clone(),
            children: Default::default(),
        };
        return (!asks_for_relations(route.read.entity, &own)).then_some(node);
    }
    (!asks_for_relations(route.read.entity, &node)).then_some(node)
}

/// Whether a live row other than `except` has this value (a tag's or type's `value`, a
/// collection's `handle`): the module's unique index would refuse it.
async fn taken(
    tx: &mut sqlx::PgConnection,
    route: &Writable,
    value: &str,
    except: &str,
) -> Result<bool, sqlx::Error> {
    let column = if route.collection { "handle" } else { "value" };
    sqlx::query_scalar(&format!(
        "select exists(select 1 from \"{}\" where deleted_at is null and \"{column}\" = $1 \
         and id <> $2)",
        route.table
    ))
    .bind(value)
    .bind(except)
    .fetch_one(&mut *tx)
    .await
}

/// The row shaped by `node`, as the reads answer it.
async fn answer(
    state: &Shared,
    route: &Writable,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let found = Graph::new(&state.db, "product")
        .fetch(route.read.entity, &[id.to_owned()], node)
        .await?;
    Ok(found
        .and_then(|mut list| list.pop())
        .and_then(|row| reply(StatusCode::OK, json!({ route.read.one_key: row }))))
}

pub async fn create(state: Shared, req: Request<Body>, route: &'static Writable) -> Response {
    auth_routes::with_body(state, req, route.table, |state, parts, body| async move {
        create_row(&state, &parts, &body, route).await
    })
    .await
}

/// `/admin/<resource>/:id`: the read in [`super::simple_one`], the update and the delete here,
/// every other method forwarded.
pub async fn one(
    state: Shared,
    id: String,
    req: Request<Body>,
    route: &'static Writable,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::simple_one(state, id, req, route.read).await;
    }
    if method == Method::POST {
        return auth_routes::with_body(state, req, route.table, |state, parts, body| async move {
            update_row(&state, &parts, &body, &id, route).await
        })
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(state, req, route.table, |state, parts, _| async move {
            delete_row(&state, &parts, &id, route).await
        })
        .await;
    }
    state.upstream.forward(req).await
}

async fn create_row(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    route: &Writable,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = answer_node(route, parts, true) else {
        return Ok(None);
    };
    let Some(c) = object_body(parts, body).and_then(|b| columns(route, &b, true)) else {
        return Ok(None);
    };
    let Some(name) = c.name else {
        return Ok(None);
    };
    // A collection's handle: the one given, or kebabCase(title) (`normalizeCreate...Input`; an
    // empty handle counts as none there).
    let handle = if route.collection {
        match c.handle.filter(|h| !h.is_empty()) {
            Some(h) => Some(h),
            None => match kebab_case(&name) {
                Some(h) => Some(h),
                None => return Ok(None),
            },
        }
    } else {
        None
    };
    let unique = handle.as_deref().unwrap_or(&name);
    let id = new_id(route.prefix);
    let mut tx = state.db.begin().await?;
    if taken(&mut tx, route, unique, "").await? {
        let column = if route.collection { "handle" } else { "value" };
        return Ok(already_exists(route.table, column, unique));
    }
    let external_id = c.external_id.flatten();
    // `metadata` as `JSON.stringify` writes it (a type's column is `json`, the others `jsonb`).
    let metadata = c
        .metadata
        .map(|m| serde_json::to_string(&Value::Object(m)).unwrap_or_default());
    if route.collection {
        // The collection's dates are the columns' defaults: the model has no `onCreate` here.
        sqlx::query(
            "insert into product_collection (id, title, handle, external_id, metadata) \
             values ($1, $2, $3, $4, $5::jsonb)",
        )
        .bind(&id)
        .bind(&name)
        .bind(&handle)
        .bind(&external_id)
        .bind(&metadata)
        .execute(&mut *tx)
        .await?;
    } else {
        let at = now();
        let cast = if route.table == "product_type" {
            "json"
        } else {
            "jsonb"
        };
        sqlx::query(&format!(
            "insert into \"{}\" (id, value, external_id, metadata, created_at, updated_at) \
             values ($1, $2, $3, $5::{cast}, $4, $4)",
            route.table
        ))
        .bind(&id)
        .bind(&name)
        .bind(&external_id)
        .bind(at)
        .bind(&metadata)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        route.module_events[0],
        "product",
        route.object,
        "created",
        &id,
    );
    published.workflow(route.workflow_events[0], &id);
    published.emit(events, "created").await;
    answer_written(state, route, &id, &node).await
}

/// The answer once the row is written: the request cannot be forwarded any more, so a read the
/// reader declines (it was checked on the same fields before, so it should not) is a 500.
async fn answer_written(
    state: &Shared,
    route: &Writable,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    Ok(Some(answer(state, route, id, node).await?.unwrap_or_else(
        || {
            crate::medusa_http::json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "code": "unknown_error", "type": "unknown_error",
                     "message": "An unknown error occurred." }),
            )
        },
    )))
}

async fn update_row(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
    route: &Writable,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = answer_node(route, parts, false) else {
        return Ok(None);
    };
    let Some(object) = object_body(parts, body) else {
        return Ok(None);
    };
    // The route's `refetchEntity(id)` before the workflow: a row that is not live is its 404,
    // whatever the (valid) body says.
    if validated(parts, &object, route.update_schema, route.query_schema) {
        let live: bool = sqlx::query_scalar(&format!(
            "select exists(select 1 from \"{}\" where id = $1 and deleted_at is null)",
            route.table
        ))
        .bind(id)
        .fetch_one(&state.db)
        .await?;
        if !live {
            return Ok(Some(crate::medusa_http::not_found(format!(
                "{} with id \"{id}\" not found",
                route.missing
            ))));
        }
    }
    let Some(c) = columns(route, &object, false) else {
        return Ok(None);
    };
    let name_col = if route.collection { "title" } else { "value" };
    let mut tx = state.db.begin().await?;
    let row: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(&format!(
        "select \"{name_col}\", {}, external_id from \"{}\" where id = $1 and deleted_at is null \
         for update",
        if route.collection {
            "handle"
        } else {
            "null::text"
        },
        route.table
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((name, handle, external_id)) = row else {
        return Ok(None);
    };
    if c.handle.as_ref().is_some_and(|h| h.is_empty()) {
        return Ok(None);
    }
    let changes = c.name.as_ref().is_some_and(|n| *n != name)
        || c.handle
            .as_ref()
            .is_some_and(|h| Some(h) != handle.as_ref())
        || c.external_id.as_ref().is_some_and(|e| *e != external_id);
    if !changes {
        return Ok(None);
    }
    let unique = if route.collection {
        c.handle.as_deref()
    } else {
        c.name.as_deref()
    };
    if let Some(u) = unique
        && taken(&mut tx, route, u, id).await?
    {
        let column = if route.collection { "handle" } else { "value" };
        return Ok(already_exists(route.table, column, u));
    }
    // A tag's or type's `value`, a collection's `title` and `handle`; `external_id` when given.
    let handle_set = if route.collection {
        "handle = coalesce($6, handle),"
    } else {
        ""
    };
    let sql = format!(
        "update \"{}\" set \"{name_col}\" = coalesce($2, \"{name_col}\"), {handle_set} \
         external_id = case when $3 then $4 else external_id end, updated_at = $5 where id = $1",
        route.table
    );
    let mut update = sqlx::query(&sql)
        .bind(id)
        .bind(&c.name)
        .bind(c.external_id.is_some())
        .bind(c.external_id.clone().flatten())
        .bind(now());
    if route.collection {
        update = update.bind(&c.handle);
    }
    update.execute(&mut *tx).await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        route.module_events[1],
        "product",
        route.object,
        "updated",
        id,
    );
    published.workflow(route.workflow_events[1], id);
    published.emit(events, "updated").await;
    answer_written(state, route, id, &node).await
}

async fn delete_row(
    state: &Shared,
    parts: &Parts,
    id: &str,
    route: &Writable,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) || parts.uri.query().is_some() {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let used = match route.table {
        "product_tag" => "select exists(select 1 from product_tags where product_tag_id = $1)",
        "product_type" => "select exists(select 1 from product where type_id = $1)",
        _ => "select exists(select 1 from product where collection_id = $1)",
    };
    let mut tx = state.db.begin().await?;
    let row: Option<bool> = sqlx::query_scalar(&format!(
        "select deleted_at is null from \"{}\" where id = $1",
        route.table
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    // No row at all: the module deletes nothing and emits nothing, the workflow still emits its
    // event and the route answers as for a deleted row.
    if row.is_none() {
        tx.commit().await?;
        let mut published = Published::new();
        published.workflow(route.workflow_events[2], id);
        published.emit(events, "deleted").await;
        return Ok(reply(
            StatusCode::OK,
            json!({ "id": id, "object": route.deleted_object, "deleted": true }),
        ));
    }
    let live = row == Some(true);
    if !live
        || sqlx::query_scalar::<_, bool>(used)
            .bind(id)
            .fetch_one(&mut *tx)
            .await?
    {
        return Ok(None);
    }
    let at = now();
    sqlx::query(&format!(
        "update \"{}\" set updated_at = $2, deleted_at = $2 where id = $1",
        route.table
    ))
    .bind(id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        route.module_events[2],
        "product",
        route.object,
        "deleted",
        id,
    );
    published.workflow(route.workflow_events[2], id);
    published.emit(events, "deleted").await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": route.deleted_object, "deleted": true }),
    ))
}

/// `POST /admin/collections/:id/products` (`batchLinkProductsToCollectionWorkflow`): one product
/// added to a live collection (its `collection_id` set, moved from any other collection) or one
/// removed from it (set to `null`); the product module's `updateCollections_` writes only a
/// product whose `collection_id` changes. Events: `product.product.updated`, then the workflow's
/// `product.updated` with `{ id }`. The answer is the collection read again with `fields` (no
/// relation). Left to Medusa: several ids, both lists, an empty body, a product that is not live,
/// removing a product the collection does not hold, adding one it holds already, and what
/// [`one`] leaves to Medusa.
pub async fn collection_products(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(state, req, "collection products", |s, p, b| async move {
        link_products(&s, &p, &b, &id).await
    })
    .await
}

async fn link_products(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    let mut change = None;
    for (k, v) in &body {
        let add = match k.as_str() {
            "add" => true,
            "remove" => false,
            _ => return Ok(None),
        };
        match v.as_array().map(Vec::as_slice) {
            Some([]) => {}
            Some([p]) if change.is_none() => match string(p) {
                Some(p) if is_id(&p) => change = Some((add, p)),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        }
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    // `batchLinkProductsToCollectionStep` retrieves the collection first when there is anything
    // to add or remove: one that is not live is the module's 404, whatever the product ids.
    let anything = ["add", "remove"].iter().any(|k| {
        body.get(*k)
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    });
    if anything
        && validated(
            parts,
            &body,
            &crate::validation::schemas::LINK,
            &crate::validation::schemas::Q_COLLECTION,
        )
    {
        let live: bool = sqlx::query_scalar(
            "select exists(select 1 from product_collection where id = $1 and deleted_at is null)",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await?;
        if !live {
            return Ok(Some(crate::medusa_http::not_found(format!(
                "ProductCollection with id: {id} was not found"
            ))));
        }
    }
    let Some((add, product)) = change else {
        return Ok(None);
    };
    let Some(node) = answer_node(&COLLECTIONS, parts, false) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let live: bool = sqlx::query_scalar(
        "select exists(select 1 from product_collection where id = $1 and deleted_at is null)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let current: Option<Option<String>> = sqlx::query_scalar(
        "select collection_id from product where id = $1 and deleted_at is null for update",
    )
    .bind(&product)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(current) = current else {
        return Ok(None);
    };
    let holds = current.as_deref() == Some(id);
    if !live || holds == add {
        return Ok(None);
    }
    sqlx::query("update product set collection_id = $2, updated_at = $3 where id = $1")
        .bind(&product)
        .bind(add.then_some(id))
        .bind(now())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "product.product.updated",
        "product",
        "product",
        "updated",
        &product,
    );
    published.workflow("product.updated", &product);
    published.emit(events, "collection products").await;
    answer_written(state, &COLLECTIONS, id, &node).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kebab_case_as_medusa() {
        assert_eq!(kebab_case("Lab Collection").unwrap(), "lab-collection");
        assert_eq!(kebab_case("LabCase Title").unwrap(), "lab-case-title");
        assert_eq!(kebab_case("a  b__c").unwrap(), "a-b-c");
        assert_eq!(kebab_case("ABC def!").unwrap(), "abc-def!");
        assert_eq!(kebab_case(" x ").unwrap(), "-x-");
        assert_eq!(kebab_case("Café").unwrap(), "café");
        assert_eq!(kebab_case("Colección Única").unwrap(), "colección-única");
        assert!(kebab_case("Ωmega").is_none());
        assert!(kebab_case("a\tb").is_none());
    }
}
