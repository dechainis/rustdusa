//! Admin API writes of customers, their addresses and customer groups, as Medusa 2.23 answers
//! them (`@medusajs/medusa/dist/api/admin/{customers,customer-groups}`, the workflows of
//! `@medusajs/core-flows/{customer,customer-group}` and the customer module). Notes:
//! `rust/research/admin-customer-writes.md`.
//!
//! - `POST /admin/customers`: `createCustomersWorkflow` with `created_by` = the admin, a guest
//!   (`has_account: false`); `customer.customer.created`, `customer.created`.
//! - `POST /admin/customers/:id`: `updateCustomersWorkflow` (the email too). `404 Customer with id
//!   "<id>" not found` for a missing one. `customer.customer.updated` only when a value changes,
//!   `customer.updated` always (an update that changes nothing publishes it alone).
//! - `DELETE /admin/customers/:id`: `removeCustomerAccountWorkflow` on a guest: the customer and
//!   its live addresses soft deleted (`cascades.delete`), the group memberships left as they are
//!   (`detach` does nothing on a soft delete); `customer.customer.deleted`, one
//!   `customer.customer-address.deleted` per address, `customer.deleted`.
//! - `POST /admin/customers/:id/addresses`, `POST` and `DELETE .../addresses/:address_id`: the
//!   address workflows of the Store API ([`crate::store::customer_writes`]) on the customer of the
//!   path. The deletion answers `{ id: <address id>, object: "customer_address", deleted: true,
//!   parent: <customer> }`.
//! - `POST /admin/customers/:id/customer-groups` and `POST /admin/customer-groups/:id/customers`:
//!   one membership added (`customer.customer-group-customer.created`) or removed (a hard delete,
//!   `.deleted`).
//! - `POST /admin/customer-groups`, `POST` and `DELETE /admin/customer-groups/:id`: the group
//!   created, updated (`404 Customer group with id "<id>" not found`) or soft deleted (its
//!   memberships stay); only the module's events (`customer.customer-group.created`...).
//!
//! Every answer is the customer or group read again with the request's `fields` by the generic
//! reader. Answered for a plain admin bearer token ([`super::admin_actor`]) with Medusa's bus
//! configured and no query key but `fields` (whose relations stay within the customer module: a
//! customer's `addresses` and `groups`, a group's `customers`, one level deep). Left to Medusa:
//! every error a workflow raises (a taken email or group name, unknown ids in a batch, a missing
//! address), `null` in a creation body, `{}` or `null` metadata on an update, `additional_data`,
//! batches of more than one id or adding and removing at once, deleting a customer with an
//! account (its auth identity), and customers with soft-deleted addresses (the unique indexes of
//! the default flags ignore `deleted_at`). This assumes the plain workflows: no hook handlers.

use super::{CUSTOMER_GROUPS, CUSTOMERS, JOINER_ALIASES, admin_actor};
use crate::{
    Shared, auth_routes,
    events::Events,
    fields::Node,
    graph::Graph,
    medusa_http,
    store::{
        cart_update,
        customer_writes::{
            AddressBody, AddressUpdate, CUSTOMER_TEXT, Published, address_body, insert_address,
            merged, metadata, now, object_body, stored_metadata, text, unknown_error,
            unset_defaults, update_metadata, write_address_update,
        },
        is_id, js_numbers, new_id, plain_query, reply, take_fields,
    },
};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{Method, StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

const CUSTOMER_CONFIG: &str = "admin/customers#retrieveTransformQueryConfig";
const GROUP_CONFIG: &str = "admin/customer-groups#retrieveTransformQueryConfig";

/// What every admin write here needs before it looks at its data: Medusa's bus, the admin of a
/// plain bearer token, and the fields of the answer.
pub(crate) struct Admin<'a> {
    pub events: &'a Events,
    pub node: Node,
    pub actor: String,
}

/// [`Admin`] for a request whose query holds only `fields`, read with the route's query
/// `config`, and whose relations are among `relations`, one level deep (the customer module's own;
/// the reader was checked on them).
pub(crate) fn prelude<'a>(
    state: &'a Shared,
    parts: &Parts,
    config: &str,
    relations: &[&str],
) -> Option<Admin<'a>> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    let actor = admin_actor(state, &parts.headers)?;
    let mut q = plain_query(parts.uri.query())?;
    let node = take_fields(&mut q, config);
    let own = node
        .children
        .iter()
        .all(|(name, child)| relations.contains(&name.as_str()) && child.children.is_empty());
    (q.is_empty() && own).then_some(Admin {
        events,
        node,
        actor: actor.actor_id,
    })
}

/// [`Admin`] for a route without a query validator (the deletions): no query at all, no body.
pub(crate) fn bare_prelude<'a>(state: &'a Shared, parts: &Parts, body: &[u8]) -> Option<Admin<'a>> {
    if parts.uri.query().is_some() || !body.is_empty() {
        return None;
    }
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    let actor = admin_actor(state, &parts.headers)?;
    Some(Admin {
        events,
        node: Node::default(),
        actor: actor.actor_id,
    })
}

/// One row of `entity` shaped by `node` (Medusa's `refetch*` helpers), `None` when the reader
/// declines it or its numbers would print differently.
pub(crate) async fn read(
    db: &sqlx::PgPool,
    module: &'static str,
    entity: &'static str,
    id: &str,
    node: &Node,
) -> Result<Option<Value>, sqlx::Error> {
    let graph = Graph::new(db, module).with_joiner_aliases(JOINER_ALIASES);
    Ok(graph
        .fetch(entity, &[id.to_owned()], node)
        .await?
        .and_then(|mut list| list.pop())
        .and_then(|mut row| js_numbers(&mut row).then_some(row)))
}

/// The answer after a write: the row read again, placed by `wrap`. When the reader declines it,
/// Medusa's own retrieve route (`path`, with the request's query and token) gives it; the write
/// cannot be forwarded any more.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn answer(
    state: &Shared,
    parts: &Parts,
    path: String,
    key: &str,
    module: &'static str,
    entity: &'static str,
    id: &str,
    node: &Node,
    wrap: impl Fn(Value) -> Value,
) -> Result<Option<Response>, sqlx::Error> {
    if let Some(res) = read(&state.db, module, entity, id, node)
        .await?
        .and_then(|row| reply(StatusCode::OK, wrap(row)))
    {
        return Ok(Some(res));
    }
    let row = medusa_get(state, parts, path, key).await;
    Ok(Some(
        row.and_then(|row| reply(StatusCode::OK, wrap(row)))
            .unwrap_or_else(unknown_error),
    ))
}

/// `GET <path>?<the request's query>` from Medusa with the request's token: the value at `key`.
async fn medusa_get(state: &Shared, parts: &Parts, path: String, key: &str) -> Option<Value> {
    let uri = match parts.uri.query() {
        Some(q) => format!("{path}?{q}"),
        None => path,
    };
    let mut read = Request::new(Body::empty());
    *read.uri_mut() = uri.parse().ok()?;
    if let Some(v) = parts.headers.get(header::AUTHORIZATION) {
        read.headers_mut().insert(header::AUTHORIZATION, v.clone());
    }
    let res = state.upstream.forward(read).await;
    if res.status() != StatusCode::OK {
        return None;
    }
    let bytes = axum::body::to_bytes(res.into_body(), 64 << 20).await.ok()?;
    serde_json::from_slice::<Value>(&bytes)
        .ok()?
        .get_mut(key)
        .map(Value::take)
}

/// A route that reads the body before deciding, forwarded with it when it declines.
async fn with_body<F, Fut>(state: Shared, req: Request<Body>, what: &str, route: F) -> Response
where
    F: FnOnce(Shared, Parts, Bytes) -> Fut,
    Fut: std::future::Future<Output = Result<Option<Response>, sqlx::Error>>,
{
    auth_routes::with_body(state, req, what, route).await
}

fn missing(message: String) -> Option<Response> {
    Some(medusa_http::not_found(message))
}

// ---------------------------------------------------------------------------------------------
// Customers

/// The body of `AdminCreateCustomer` / `AdminUpdateCustomer` this port takes.
#[derive(Default)]
struct CustomerBody {
    /// `Some(None)`: `null` (updates only).
    email: Option<Option<String>>,
    text: Vec<(&'static str, Option<String>)>,
    metadata: Option<Map<String, Value>>,
    /// `metadata: {}` on an update: merged into stored metadata that is a non-empty object, it
    /// changes nothing (anything else is left to Medusa).
    empty_metadata: bool,
}

/// On creation: strings (an email zod and Medusa accept alike) and a metadata object, no `null`.
/// On an update: `null` for the text columns and the email too, metadata only as a non-empty
/// object (it is merged; `{}` and `null` are assigned and left to Medusa).
fn customer_body(body: &Map<String, Value>, update: bool) -> Option<CustomerBody> {
    let mut out = CustomerBody::default();
    for (key, value) in body {
        match key.as_str() {
            "email" => {
                out.email = Some(match value {
                    Value::Null if update => None,
                    v => Some(cart_update::plain_email(v.as_str()?)?.to_owned()),
                });
            }
            "metadata" if update && value.as_object().is_some_and(Map::is_empty) => {
                out.empty_metadata = true;
            }
            "metadata" if update => out.metadata = Some(update_metadata(value)?),
            "metadata" => out.metadata = Some(metadata(value)?),
            // `additional_data` goes to the workflow's hook, which a plain Medusa leaves empty
            // (its shape was validated by `validation::layer`).
            "additional_data" => {}
            k => {
                let column = CUSTOMER_TEXT.into_iter().find(|c| *c == k)?;
                let v = text(value)?;
                if v.is_none() && !update {
                    return None;
                }
                out.text.push((column, v));
            }
        }
    }
    Some(out)
}

/// `GET` and `POST /admin/customers`.
pub async fn customers(State(state): State<Shared>, req: Request<Body>) -> Response {
    if req.method() == Method::POST {
        return with_body(
            state,
            req,
            "admin create customer",
            |state, parts, body| async move { create_customer(&state, &parts, &body).await },
        )
        .await;
    }
    if req.method() == Method::GET {
        return super::list(&CUSTOMERS)(State(state), req).await;
    }
    state.upstream.forward(req).await
}

/// `GET`, `POST` and `DELETE /admin/customers/:id`.
pub async fn customer(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::retrieve(&CUSTOMERS)(State(state), Path(id), req).await;
    }
    if method == Method::POST {
        return with_body(
            state,
            req,
            "admin update customer",
            |state, parts, body| async move { update_customer(&state, &parts, &body, &id).await },
        )
        .await;
    }
    if method == Method::DELETE {
        return with_body(
            state,
            req,
            "admin delete customer",
            |state, parts, body| async move { delete_customer(&state, &parts, &body, &id).await },
        )
        .await;
    }
    state.upstream.forward(req).await
}

async fn customer_answer(
    state: &Shared,
    parts: &Parts,
    id: &str,
    node: &Node,
    wrap: impl Fn(Value) -> Value,
) -> Result<Option<Response>, sqlx::Error> {
    answer(
        state,
        parts,
        format!("/admin/customers/{id}"),
        "customer",
        "customer",
        "Customer",
        id,
        node,
        wrap,
    )
    .await
}

async fn create_customer(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(new) = object_body(&parts.headers, body).and_then(|b| customer_body(&b, false)) else {
        return Ok(None);
    };
    let Some(admin) = prelude(state, parts, CUSTOMER_CONFIG, &["addresses", "groups"]) else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    // The unique index on (email, has_account) of live rows: another guest with this email is
    // the module's error, Postgres' violation as `dbErrorMapper` writes it (the transaction is
    // rolled back).
    let id = new_id("cus");
    let now = now();
    let column = |name: &str| {
        new.text
            .iter()
            .find(|(c, _)| *c == name)
            .and_then(|(_, v)| v.clone())
    };
    let inserted = sqlx::query(
        "insert into customer (id, company_name, first_name, last_name, email, phone, \
           has_account, metadata, created_by, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $6, false, $7, $8, $9, $9)",
    )
    .bind(&id)
    .bind(column("company_name"))
    .bind(column("first_name"))
    .bind(column("last_name"))
    .bind(new.email.clone().flatten())
    .bind(column("phone"))
    .bind(new.metadata.clone().map(Value::Object))
    .bind(&admin.actor)
    .bind(now)
    .execute(&mut *tx)
    .await;
    if let Err(err) = &inserted
        && let Some(answer) = crate::inventory_depth::db_error(err)
    {
        return Ok(Some(answer));
    }
    inserted?;
    tx.commit().await?;

    let mut published = Published::new();
    published.module("customer.customer.created", "customer", "created", &id);
    published.workflow("customer.created", &id);
    published
        .emit(admin.events, &format!("customer {id} created"))
        .await;
    customer_answer(state, parts, &id, &admin.node, |c| json!({ "customer": c })).await
}

async fn update_customer(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(update) = object_body(&parts.headers, body).and_then(|b| customer_body(&b, true))
    else {
        return Ok(None);
    };
    if !is_id(id) {
        return Ok(None);
    }
    let Some(admin) = prelude(state, parts, CUSTOMER_CONFIG, &["addresses", "groups"]) else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    let row = sqlx::query(
        "select company_name, first_name, last_name, phone, email, has_account, metadata \
         from customer where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(missing(format!("Customer with id \"{id}\" not found")));
    };
    if read(&state.db, "customer", "Customer", id, &admin.node)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let mut columns: Vec<(&str, Option<String>)> = CUSTOMER_TEXT
        .into_iter()
        .map(|c| (c, row.get::<Option<String>, _>(c)))
        .collect();
    let mut email: Option<String> = row.get("email");
    let has_account: bool = row.get("has_account");
    let Some(stored) = stored_metadata(row.get("metadata")) else {
        return Ok(None);
    };
    let mut changed = false;
    for (column, value) in update.text {
        let slot = columns
            .iter_mut()
            .find(|(c, _)| *c == column)
            .expect("known column");
        changed |= slot.1 != value;
        slot.1 = value;
    }
    if let Some(new) = update.email
        && new != email
    {
        // A taken email is Postgres' unique violation, mapped below.
        let _ = has_account;
        changed = true;
        email = new;
    }
    let mut meta = stored.clone();
    if update.empty_metadata && !stored.as_ref().is_some_and(|m| !m.is_empty()) {
        return Ok(None);
    }
    if let Some(new) = &update.metadata {
        let m = merged(&stored, new);
        changed |= stored.as_ref() != Some(&m);
        meta = Some(m);
    }
    let mut published = Published::new();
    if changed {
        let value = |name: &str| {
            columns
                .iter()
                .find(|(c, _)| *c == name)
                .and_then(|(_, v)| v.clone())
        };
        let updated = sqlx::query(
            "update customer set company_name = $2, first_name = $3, last_name = $4, phone = $5, \
               email = $6, metadata = $7, updated_at = $8 where id = $1",
        )
        .bind(id)
        .bind(value("company_name"))
        .bind(value("first_name"))
        .bind(value("last_name"))
        .bind(value("phone"))
        .bind(email)
        .bind(meta.map(Value::Object))
        .bind(now())
        .execute(&mut *tx)
        .await;
        if let Err(err) = &updated
            && let Some(answer) = crate::inventory_depth::db_error(err)
        {
            return Ok(Some(answer));
        }
        updated?;
        published.module("customer.customer.updated", "customer", "updated", id);
    }
    tx.commit().await?;
    // The workflow's event is published whether anything changed or not.
    published.workflow("customer.updated", id);
    published
        .emit(admin.events, &format!("customer {id} updated"))
        .await;
    customer_answer(state, parts, id, &admin.node, |c| json!({ "customer": c })).await
}

async fn delete_customer(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(admin) = bare_prelude(state, parts, body) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let has_account: Option<bool> = sqlx::query_scalar(
        "select has_account from customer where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    // A customer that is not there (missing or already deleted): `useQueryGraphStep` finds
    // nothing, `deleteCustomersStep` deletes nothing, no auth identity is looked for; only the
    // workflow's `customer.deleted` is published.
    if has_account.is_none() {
        drop(tx);
        let mut published = Published::new();
        published.workflow("customer.deleted", id);
        published
            .emit(admin.events, &format!("customer {id} deleted"))
            .await;
        return Ok(reply(
            StatusCode::OK,
            json!({ "id": id, "object": "customer", "deleted": true }),
        ));
    }
    // One with an account (its auth identity is removed or changed too) is left to Medusa.
    if has_account != Some(false) {
        return Ok(None);
    }
    let now = now();
    sqlx::query("update customer set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    // `cascades({ delete: ["addresses"] })`: the live addresses are soft deleted with it.
    let addresses: Vec<String> = sqlx::query_scalar(
        "update customer_address set deleted_at = $2, updated_at = $2 \
         where customer_id = $1 and deleted_at is null returning id",
    )
    .bind(id)
    .bind(now)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut published = Published::new();
    published.module("customer.customer.deleted", "customer", "deleted", id);
    for address in &addresses {
        published.module(
            "customer.customer-address.deleted",
            "customer_address",
            "deleted",
            address,
        );
    }
    published.workflow("customer.deleted", id);
    published
        .emit(admin.events, &format!("customer {id} deleted"))
        .await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "customer", "deleted": true }),
    ))
}

// ---------------------------------------------------------------------------------------------
// A customer's addresses

/// `GET` and `POST /admin/customers/:id/addresses`.
pub async fn addresses(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if req.method() == Method::POST {
        return with_body(
            state,
            req,
            "admin create address",
            |state, parts, body| async move { create_address(&state, &parts, &body, &id).await },
        )
        .await;
    }
    if req.method() == Method::GET {
        return super::customer_addresses(State(state), Path(id), req).await;
    }
    state.upstream.forward(req).await
}

/// `GET`, `POST` and `DELETE /admin/customers/:id/addresses/:address_id`.
pub async fn address(
    State(state): State<Shared>,
    Path((id, address_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::customer_address(State(state), Path((id, address_id)), req).await;
    }
    if method == Method::POST {
        return with_body(
            state,
            req,
            "admin update address",
            |state, parts, body| async move {
                update_address(&state, &parts, &body, &id, &address_id).await
            },
        )
        .await;
    }
    if method == Method::DELETE {
        return with_body(
            state,
            req,
            "admin delete address",
            |state, parts, body| async move {
                delete_address(&state, &parts, &body, &id, &address_id).await
            },
        )
        .await;
    }
    state.upstream.forward(req).await
}

/// The customer of the path, live, locked for this transaction, when the answer can be built
/// for it and none of its addresses is soft deleted (the unique indexes on the default flags
/// count them, Medusa's lists do not).
async fn lock_customer(
    state: &Shared,
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    node: &Node,
) -> Result<bool, sqlx::Error> {
    let found: Option<bool> = sqlx::query_scalar(
        "select exists(select 1 from customer_address a where a.customer_id = c.id \
           and a.deleted_at is not null) \
         from customer c where c.id = $1 and c.deleted_at is null for update of c",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    if found != Some(false) {
        return Ok(false);
    }
    Ok(read(&state.db, "customer", "Customer", id, node)
        .await?
        .is_some())
}

/// The address routes' prelude: an id in the path and the fields of the answer.
fn address_prelude<'a>(state: &'a Shared, parts: &Parts, id: &str) -> Option<Admin<'a>> {
    if !is_id(id) {
        return None;
    }
    prelude(state, parts, CUSTOMER_CONFIG, &["addresses", "groups"])
}

async fn create_address(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    customer: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(body) = object_body(&parts.headers, body).and_then(|b| address_body(&b, false)) else {
        return Ok(None);
    };
    let Some(admin) = address_prelude(state, parts, customer) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    // `createCustomerAddressesWorkflow` does not look the customer up: a customer with no row at
    // all is the foreign key's error (the unset steps find no address of it), mapped as
    // `dbErrorMapper` does; the transaction is rolled back. A soft-deleted one is left to Medusa.
    if !lock_customer(state, &mut tx, customer, &admin.node).await? {
        let exists: bool = sqlx::query_scalar("select exists(select 1 from customer where id = $1)")
            .bind(customer)
            .fetch_one(&mut *tx)
            .await?;
        if exists {
            return Ok(None);
        }
        let attempt = insert_address(&mut tx, customer, &body, now()).await;
        return Ok(attempt
            .err()
            .and_then(|err| crate::inventory_depth::db_error(&err)));
    }
    let now = now();
    let mut published = Published::new();
    unset_defaults(&mut tx, customer, &body, &mut published, now).await?;
    let id = insert_address(&mut tx, customer, &body, now).await?;
    tx.commit().await?;

    published.module(
        "customer.customer-address.created",
        "customer_address",
        "created",
        &id,
    );
    published
        .emit(admin.events, &format!("address {id} created"))
        .await;
    customer_answer(
        state,
        parts,
        customer,
        &admin.node,
        |c| json!({ "customer": c }),
    )
    .await
}

async fn update_address(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    customer: &str,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(body): Option<AddressBody> =
        object_body(&parts.headers, body).and_then(|b| address_body(&b, true))
    else {
        return Ok(None);
    };
    if !is_id(id) {
        return Ok(None);
    }
    let Some(admin) = address_prelude(state, parts, customer) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    if !lock_customer(state, &mut tx, customer, &admin.node).await? {
        return Ok(None);
    }
    let now = now();
    let mut published = Published::new();
    // The admin route has no `validateCustomerAddress`: an address that is not the customer's
    // (or none at all) matches no row of the selector `{ id, customer_id }`, so the unset steps
    // find no customer and the update writes nothing; the customer is answered, nothing
    // published.
    match write_address_update(&mut tx, customer, id, &body, &mut published, now).await? {
        None => return Ok(None),
        Some(AddressUpdate::Missing) => {
            drop(tx);
            return customer_answer(
                state,
                parts,
                customer,
                &admin.node,
                |c| json!({ "customer": c }),
            )
            .await;
        }
        Some(AddressUpdate::Unchanged) => {}
        Some(AddressUpdate::Written) => {
            published.module(
                "customer.customer-address.updated",
                "customer_address",
                "updated",
                id,
            );
        }
    }
    tx.commit().await?;
    published
        .emit(admin.events, &format!("address {id} updated"))
        .await;
    customer_answer(
        state,
        parts,
        customer,
        &admin.node,
        |c| json!({ "customer": c }),
    )
    .await
}

async fn delete_address(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    customer: &str,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !body.is_empty() || !is_id(id) {
        return Ok(None);
    }
    let Some(admin) = address_prelude(state, parts, customer) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    if !lock_customer(state, &mut tx, customer, &admin.node).await? {
        return Ok(None);
    }
    // `deleteCustomerAddressesWorkflow({ ids: [id] })` deletes the address whoever it belongs to;
    // only the customer's own is answered here.
    let deleted = sqlx::query(
        "delete from customer_address where id = $1 and customer_id = $2 and deleted_at is null",
    )
    .bind(id)
    .bind(customer)
    .execute(&mut *tx)
    .await?;
    if deleted.rows_affected() != 1 {
        // An id no address has (not even a deleted one): `deleteCustomerAddresses` deletes
        // nothing and publishes nothing; the customer is answered as the parent.
        let exists: bool =
            sqlx::query_scalar("select exists(select 1 from customer_address where id = $1)")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        if exists {
            return Ok(None);
        }
        drop(tx);
        let address = id.to_owned();
        return customer_answer(state, parts, customer, &admin.node, move |c| {
            json!({ "id": address, "object": "customer_address", "deleted": true, "parent": c })
        })
        .await;
    }
    tx.commit().await?;

    let mut published = Published::new();
    published.module(
        "customer.customer-address.deleted",
        "customer_address",
        "deleted",
        id,
    );
    published
        .emit(admin.events, &format!("address {id} deleted"))
        .await;
    let address = id.to_owned();
    customer_answer(state, parts, customer, &admin.node, move |c| {
        json!({ "id": address, "object": "customer_address", "deleted": true, "parent": c })
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Group memberships

/// The body of `createLinkBody()` this port takes: one id to add or one to remove. `true` for
/// an addition.
fn link_body(body: &Map<String, Value>) -> Option<(bool, String)> {
    let one = |v: &Value| match v.as_array()?.as_slice() {
        [Value::String(id)] if is_id(id) => Some(id.clone()),
        _ => None,
    };
    match (body.len(), body.get("add"), body.get("remove")) {
        (1, Some(v), None) => Some((true, one(v)?)),
        (1, None, Some(v)) => Some((false, one(v)?)),
        _ => None,
    }
}

/// `POST /admin/customers/:id/customer-groups`: `linkCustomerGroupsToCustomerWorkflow`.
pub async fn customer_groups(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "admin customer groups",
        |state, parts, body| async move {
            let Some((add, group)) = object_body(&parts.headers, &body).and_then(|b| link_body(&b))
            else {
                return Ok(None);
            };
            if !is_id(&id) {
                return Ok(None);
            }
            let Some(admin) = prelude(&state, &parts, CUSTOMER_CONFIG, &["addresses", "groups"])
            else {
                return Ok(None);
            };
            if !link(&state, &admin, &id, &group, add).await? {
                return match add {
                    true => link_missing(&state, &id, &group).await,
                    false => Ok(None),
                };
            }
            customer_answer(
                &state,
                &parts,
                &id,
                &admin.node,
                |c| json!({ "customer": c }),
            )
            .await
        },
    )
    .await
}

/// `POST /admin/customer-groups/:id/customers`: `linkCustomersToCustomerGroupWorkflow`.
pub async fn group_customers(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "admin group customers",
        |state, parts, body| async move {
            let Some((add, customer)) =
                object_body(&parts.headers, &body).and_then(|b| link_body(&b))
            else {
                return Ok(None);
            };
            if !is_id(&id) {
                return Ok(None);
            }
            let Some(admin) = prelude(&state, &parts, GROUP_CONFIG, &["customers"]) else {
                return Ok(None);
            };
            if !link(&state, &admin, &customer, &id, add).await? {
                return match add {
                    true => link_missing(&state, &customer, &id).await,
                    false => Ok(None),
                };
            }
            group_answer(&state, &parts, &id, &admin.node).await
        },
    )
    .await
}

/// `addCustomerToGroup` (a new `customer_group_customer` row, `created_by` and `metadata` null)
/// or `removeCustomerFromGroup` (the live rows of the pair, hard deleted) for one pair, both live.
/// False (nothing written) for what is left to Medusa: a missing customer or group, a pair
/// already linked when adding (Medusa adds a second row), a pair linked twice when removing, or
/// an answer the reader declines.
async fn link(
    state: &Shared,
    admin: &Admin<'_>,
    customer: &str,
    group: &str,
    add: bool,
) -> Result<bool, sqlx::Error> {
    let mut tx = state.db.begin().await?;
    let live: Option<(bool, bool)> = sqlx::query_as(
        "select exists(select 1 from customer where id = $1 and deleted_at is null), \
           exists(select 1 from customer_group where id = $2 and deleted_at is null)",
    )
    .bind(customer)
    .bind(group)
    .fetch_optional(&mut *tx)
    .await?;
    if live != Some((true, true)) {
        return Ok(false);
    }
    sqlx::query("select 1 from customer where id = $1 for update")
        .bind(customer)
        .execute(&mut *tx)
        .await?;
    let rows: Vec<String> = sqlx::query_scalar(
        "select id from customer_group_customer where customer_id = $1 \
           and customer_group_id = $2 and deleted_at is null",
    )
    .bind(customer)
    .bind(group)
    .fetch_all(&mut *tx)
    .await?;
    let mut published = Published::new();
    if add {
        if !rows.is_empty() {
            return Ok(false);
        }
        let id = new_id("cusgc");
        sqlx::query(
            "insert into customer_group_customer (id, customer_id, customer_group_id, \
               created_at, updated_at) values ($1, $2, $3, $4, $4)",
        )
        .bind(&id)
        .bind(customer)
        .bind(group)
        .bind(now())
        .execute(&mut *tx)
        .await?;
        published.module(
            "customer.customer-group-customer.created",
            "customer_group_customer",
            "created",
            &id,
        );
    } else {
        match rows.as_slice() {
            [] => {}
            [id] => {
                sqlx::query("delete from customer_group_customer where id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                published.module(
                    "customer.customer-group-customer.deleted",
                    "customer_group_customer",
                    "deleted",
                    id,
                );
            }
            _ => return Ok(false),
        }
    }
    tx.commit().await?;
    published
        .emit(
            admin.events,
            &format!("group {group} membership of {customer}"),
        )
        .await;
    Ok(true)
}

/// `addCustomerToGroup` (the step inserts without looking either row up) for a pair where the
/// customer or the group has no row at all: the foreign key's error, as `dbErrorMapper` writes
/// it, the transaction rolled back. `None` for anything else (a soft-deleted row satisfies the
/// key: left to Medusa).
async fn link_missing(
    state: &Shared,
    customer: &str,
    group: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let mut tx = state.db.begin().await?;
    let rows: (bool, bool) = sqlx::query_as(
        "select exists(select 1 from customer where id = $1), \
           exists(select 1 from customer_group where id = $2)",
    )
    .bind(customer)
    .bind(group)
    .fetch_one(&mut *tx)
    .await?;
    if rows == (true, true) {
        return Ok(None);
    }
    let attempt = sqlx::query(
        "insert into customer_group_customer (id, customer_id, customer_group_id, \
           created_at, updated_at) values ($1, $2, $3, $4, $4)",
    )
    .bind(new_id("cusgc"))
    .bind(customer)
    .bind(group)
    .bind(now())
    .execute(&mut *tx)
    .await;
    Ok(attempt
        .err()
        .and_then(|err| crate::inventory_depth::db_error(&err)))
}

// ---------------------------------------------------------------------------------------------
// Customer groups

/// The body of `AdminCreateCustomerGroup` / `AdminUpdateCustomerGroup` this port takes: `name`
/// a string, `metadata` an object (on creation `null` too; on an update only a non-empty one,
/// which is merged).
struct GroupBody {
    name: Option<String>,
    /// `Some(None)`: `null`.
    metadata: Option<Option<Map<String, Value>>>,
}

fn group_body(body: &Map<String, Value>, update: bool) -> Option<GroupBody> {
    let mut out = GroupBody {
        name: None,
        metadata: None,
    };
    for (key, value) in body {
        match key.as_str() {
            "name" => match value {
                Value::String(s) if !s.contains('\0') => out.name = Some(s.clone()),
                _ => return None,
            },
            "metadata" if update => out.metadata = Some(Some(update_metadata(value)?)),
            "metadata" if value.is_null() => out.metadata = Some(None),
            "metadata" => out.metadata = Some(Some(metadata(value)?)),
            _ => return None,
        }
    }
    (update || out.name.is_some()).then_some(out)
}

async fn group_answer(
    state: &Shared,
    parts: &Parts,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    answer(
        state,
        parts,
        format!("/admin/customer-groups/{id}"),
        "customer_group",
        "customer",
        "CustomerGroup",
        id,
        node,
        |g| json!({ "customer_group": g }),
    )
    .await
}

/// `GET` and `POST /admin/customer-groups`.
pub async fn groups(State(state): State<Shared>, req: Request<Body>) -> Response {
    if req.method() == Method::POST {
        return with_body(
            state,
            req,
            "admin create group",
            |state, parts, body| async move { create_group(&state, &parts, &body).await },
        )
        .await;
    }
    if req.method() == Method::GET {
        return super::list(&CUSTOMER_GROUPS)(State(state), req).await;
    }
    state.upstream.forward(req).await
}

/// `GET`, `POST` and `DELETE /admin/customer-groups/:id`.
pub async fn group(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::retrieve(&CUSTOMER_GROUPS)(State(state), Path(id), req).await;
    }
    if method == Method::POST {
        return with_body(
            state,
            req,
            "admin update group",
            |state, parts, body| async move { update_group(&state, &parts, &body, &id).await },
        )
        .await;
    }
    if method == Method::DELETE {
        return with_body(
            state,
            req,
            "admin delete group",
            |state, parts, body| async move { delete_group(&state, &parts, &body, &id).await },
        )
        .await;
    }
    state.upstream.forward(req).await
}

async fn create_group(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(GroupBody {
        name: Some(name),
        metadata,
    }) = object_body(&parts.headers, body).and_then(|b| group_body(&b, false))
    else {
        return Ok(None);
    };
    let Some(admin) = prelude(state, parts, GROUP_CONFIG, &["customers"]) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    // A taken name is the unique index's violation, mapped as `dbErrorMapper` does.
    let id = new_id("cusgroup");
    let inserted = sqlx::query(
        "insert into customer_group (id, name, metadata, created_by, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $5)",
    )
    .bind(&id)
    .bind(&name)
    .bind(metadata.flatten().map(Value::Object))
    .bind(&admin.actor)
    .bind(now())
    .execute(&mut *tx)
    .await;
    if let Err(err) = &inserted
        && let Some(answer) = crate::inventory_depth::db_error(err)
    {
        return Ok(Some(answer));
    }
    inserted?;
    tx.commit().await?;

    let mut published = Published::new();
    published.module(
        "customer.customer-group.created",
        "customer_group",
        "created",
        &id,
    );
    published
        .emit(admin.events, &format!("group {id} created"))
        .await;
    group_answer(state, parts, &id, &admin.node).await
}

async fn update_group(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(update) = object_body(&parts.headers, body).and_then(|b| group_body(&b, true)) else {
        return Ok(None);
    };
    if !is_id(id) {
        return Ok(None);
    }
    let Some(admin) = prelude(state, parts, GROUP_CONFIG, &["customers"]) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row: Option<(String, Option<Value>)> = sqlx::query_as(
        "select name, metadata from customer_group where id = $1 and deleted_at is null \
         for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((mut name, stored)) = row else {
        return Ok(missing(format!(
            "Customer group with id \"{id}\" not found"
        )));
    };
    if read(&state.db, "customer", "CustomerGroup", id, &admin.node)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let Some(stored) = stored_metadata(stored) else {
        return Ok(None);
    };
    let mut changed = false;
    if let Some(new) = update.name
        && new != name
    {
        // A taken name is the unique index's violation, mapped below.
        changed = true;
        name = new;
    }
    let mut meta = stored.clone();
    if let Some(Some(new)) = &update.metadata {
        let m = merged(&stored, new);
        changed |= stored.as_ref() != Some(&m);
        meta = Some(m);
    }
    let mut published = Published::new();
    if changed {
        let updated = sqlx::query(
            "update customer_group set name = $2, metadata = $3, updated_at = $4 where id = $1",
        )
        .bind(id)
        .bind(&name)
        .bind(meta.map(Value::Object))
        .bind(now())
        .execute(&mut *tx)
        .await;
        if let Err(err) = &updated
            && let Some(answer) = crate::inventory_depth::db_error(err)
        {
            return Ok(Some(answer));
        }
        updated?;
        published.module(
            "customer.customer-group.updated",
            "customer_group",
            "updated",
            id,
        );
    }
    tx.commit().await?;
    published
        .emit(admin.events, &format!("group {id} updated"))
        .await;
    group_answer(state, parts, id, &admin.node).await
}

async fn delete_group(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(admin) = bare_prelude(state, parts, body) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    // `softDeleteCustomerGroups`; the memberships are not touched (`detach` does nothing on a
    // soft delete). A group that is not live is not found by the soft delete: nothing written or
    // published, the same answer.
    let deleted = sqlx::query(
        "update customer_group set deleted_at = $2, updated_at = $2 \
         where id = $1 and deleted_at is null",
    )
    .bind(id)
    .bind(now())
    .execute(&mut *tx)
    .await?;
    if deleted.rows_affected() != 1 {
        drop(tx);
        return Ok(reply(
            StatusCode::OK,
            json!({ "id": id, "object": "customer_group", "deleted": true }),
        ));
    }
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "customer.customer-group.deleted",
        "customer_group",
        "deleted",
        id,
    );
    published
        .emit(admin.events, &format!("group {id} deleted"))
        .await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "customer_group", "deleted": true }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(s: &str) -> Map<String, Value> {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn customer_bodies() {
        let c = customer_body(&body(r#"{"email":"a@b.co","first_name":"A"}"#), false).unwrap();
        assert_eq!(c.email, Some(Some("a@b.co".into())));
        assert!(customer_body(&body(r#"{}"#), false).is_some());
        for bad in [
            r#"{"first_name":null}"#,
            r#"{"email":null}"#,
            r#"{"email":"nope"}"#,
            r#"{"has_account":true}"#,
            r#"{"metadata":null}"#,
        ] {
            assert!(customer_body(&body(bad), false).is_none(), "{bad}");
        }
        let u = customer_body(&body(r#"{"email":null,"phone":null}"#), true).unwrap();
        assert_eq!(u.email, Some(None));
        assert!(customer_body(&body(r#"{"metadata":{}}"#), true).unwrap().empty_metadata);
        assert!(customer_body(&body(r#"{"additional_data":{}}"#), false).is_some());
        assert!(customer_body(&body(r#"{"metadata":null}"#), true).is_none());
    }

    #[test]
    fn link_bodies() {
        assert_eq!(
            link_body(&body(r#"{"add":["cus_1"]}"#)),
            Some((true, "cus_1".into()))
        );
        assert_eq!(
            link_body(&body(r#"{"remove":["cus_1"]}"#)),
            Some((false, "cus_1".into()))
        );
        for bad in [
            r#"{}"#,
            r#"{"add":[]}"#,
            r#"{"add":["a","b"]}"#,
            r#"{"add":["a"],"remove":["b"]}"#,
            r#"{"add":"a"}"#,
            r#"{"add":["a"],"x":1}"#,
        ] {
            assert!(link_body(&body(bad)).is_none(), "{bad}");
        }
    }

    #[test]
    fn group_bodies() {
        assert!(group_body(&body(r#"{"metadata":{}}"#), false).is_none());
        let g = group_body(&body(r#"{"name":"VIP","metadata":null}"#), false).unwrap();
        assert!(matches!(g.metadata, Some(None)));
        assert!(group_body(&body(r#"{}"#), true).is_some());
        assert!(group_body(&body(r#"{"metadata":null}"#), true).is_none());
        assert!(group_body(&body(r#"{"name":1}"#), true).is_none());
    }
}
