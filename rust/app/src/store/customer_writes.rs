//! The customer account writes of the Store API, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/store/customers`, the workflows of `@medusajs/core-flows/customer`
//! and the customer module). See `rust/research/customer-writes.md` for the whole path.
//!
//! - `POST /store/customers`: `createCustomerAccountWorkflow` with the actorless token of a
//!   registration. `validateCustomerAccountCreation` (the email must be the identity's; no customer
//!   with that email may have an account, a guest may), the customer created with
//!   `has_account: true` (`customer.customer.created`, `customer.created`), then
//!   `setAuthAppMetadataStep` sets `app_metadata.customer_id` on the auth identity (no event);
//! - `POST /store/customers/me`: `updateCustomersWorkflow` on the logged-in customer: names,
//!   phone, company, and `metadata` merged as `mergeMetadata` does (`""` removes a key);
//!   `customer.customer.updated` and `customer.updated` (an update that changes nothing writes
//!   nothing and publishes `customer.updated` alone);
//! - `POST /store/customers/me/addresses` and `POST .../addresses/:id`: the address workflows.
//!   `is_default_shipping: true` (or billing) first sets the flag to `false` on every address of
//!   the customer that has it (`maybeUnsetDefault*AddressesStep`, one
//!   `customer.customer-address.updated` per address, the updated address itself included), then
//!   the address is created or updated (`customer.customer-address.created` / `.updated`);
//! - `DELETE /store/customers/me/addresses/:id`: the row is deleted, not soft deleted
//!   (`deleteCustomerAddresses`), with `customer.customer-address.deleted`, and the answer is
//!   `{ id: <the customer's id>, object: "address", deleted: true, parent: <customer> }`.
//!
//! Every answer is the customer read again with the request's `fields` (Medusa's
//! `refetchCustomer`), by the generic reader. The writes of one request are one transaction that
//! locks the customer (or, on creation, the auth identity) row; the events are published after it
//! commits ([`crate::events`]).
//!
//! Refusals answered on creation: a missing auth identity (`404`) and an email whose customer has
//! an account (`422`), both read before anything is written; and, when these routes decline,
//! the middlewares' ([`super::store_depth`]): no publishable key, the zod errors of the body and
//! the query, a token with an actor on creation (`Request already authenticated as a customer.`).
//!
//! What stays Medusa's: cookies (sessions), a query other than `fields`, `fields` reaching beyond
//! the customer and its addresses (`orders`), a body with any key or value these routes do not take
//! as is (unknown keys, `additional_data`, a value that is not a string, `null` on creation or for
//! `metadata` on an update, a string with NUL, metadata JavaScript would write differently or
//! holding `__proto__`), the errors the workflows raise past the ones answered here (an email that
//! is not the identity's, an identity already linked),
//! customers or
//! addresses that are soft deleted, and identities with more than one provider identity or with an
//! `email` in their `user_metadata`. This assumes the plain workflows: no hook handlers
//! (`validate`, `customersCreated`, `addressesCreated`...).

use super::{answerable, is_id, js_numbers, new_id, plain_query, reply, take_fields};
use crate::{
    Shared, auth, auth_routes,
    events::{Event, Events},
    fields::Node,
    graph::Graph,
    medusa_http,
    store::cart_update,
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, Method, StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

const CONFIG: &str = "store/customers#retrieveTransformQueryConfig";

/// The text columns a customer update or creation takes.
pub(crate) const CUSTOMER_TEXT: [&str; 4] = ["company_name", "first_name", "last_name", "phone"];

/// The text columns of an address (`AddressPayload` and `address_name`), in table order.
pub(crate) const ADDRESS_TEXT: [&str; 11] = [
    "address_name",
    "company",
    "first_name",
    "last_name",
    "address_1",
    "address_2",
    "city",
    "country_code",
    "province",
    "postal_code",
    "phone",
];

pub(crate) const FLAGS: [&str; 2] = ["is_default_shipping", "is_default_billing"];

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create customer",
        |state, parts, body| async move {
            match create_customer(&state, &parts, &body).await? {
                Some(answer) => Ok(Some(answer)),
                None => super::store_depth::customer_create_refusal(&state, &parts, &body).await,
            }
        },
    )
    .await
}

pub async fn update_me(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "update customer",
        |state, parts, body| async move {
            match update_customer(&state, &parts, &body).await? {
                Some(answer) => Ok(Some(answer)),
                None => super::store_depth::customer_update_refusal(&state, &parts, &body).await,
            }
        },
    )
    .await
}

pub async fn create_address(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create address",
        |state, parts, body| async move { add_address(&state, &parts, &body).await },
    )
    .await
}

/// `/store/customers/me/addresses/:id`: the read in [`super::customers::address`], the update and
/// the deletion here, every other method forwarded.
pub async fn address(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::customers::address(State(state), Path(id), req).await;
    }
    if method == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "update address",
            |state, parts, body| async move { update_address(&state, &parts, &body, &id).await },
        )
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(
            state,
            req,
            "delete address",
            |state, parts, body| async move { delete_address(&state, &parts, &body, &id).await },
        )
        .await;
    }
    state.upstream.forward(req).await
}

/// The field tree of the answer, when the query holds only `fields` and they stay within the
/// customer module (the customer and its addresses).
fn answer_node(parts: &Parts) -> Option<Node> {
    let mut q = plain_query(parts.uri.query())?;
    let node = take_fields(&mut q, CONFIG);
    let own = node
        .children
        .iter()
        .all(|(name, child)| name == "addresses" && child.children.is_empty());
    (q.is_empty() && own).then_some(node)
}

/// What every write here needs before it looks at the body: ported routes on, Medusa's bus, no
/// cookie, the fields of the answer, a valid publishable key and no header only Medusa handles.
async fn prelude<'a>(state: &'a Shared, parts: &Parts) -> Option<(&'a Events, Node)> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    let node = answer_node(parts)?;
    answerable(state, &parts.headers)
        .await
        .then_some((events, node))
}

/// A JSON object body, when the request says it is JSON.
pub(crate) fn object_body(headers: &HeaderMap, body: &[u8]) -> Option<Map<String, Value>> {
    if !auth_routes::is_json(headers) {
        return None;
    }
    match serde_json::from_slice(body).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// A text value as Postgres stores it from JavaScript: a string without NUL, or `null`.
pub(crate) fn text(v: &Value) -> Option<Option<String>> {
    match v {
        Value::Null => Some(None),
        Value::String(s) if !s.contains('\0') => Some(Some(s.clone())),
        _ => None,
    }
}

/// A metadata object as `JSON.parse`, zod's `record` and `JSON.stringify` leave it, with numbers
/// written as JavaScript writes them. `None` for anything that would come out differently: a
/// `__proto__` key (zod's copy turns it into the prototype), NUL (Postgres refuses it in `jsonb`),
/// a number JavaScript prints in another form.
pub(crate) fn metadata(v: &Value) -> Option<Map<String, Value>> {
    fn clean(v: &Value) -> bool {
        match v {
            Value::String(s) => !s.contains('\0'),
            Value::Array(a) => a.iter().all(clean),
            Value::Object(m) => m
                .iter()
                .all(|(k, v)| k != "__proto__" && !k.contains('\0') && clean(v)),
            _ => true,
        }
    }
    let Value::Object(m) = v else { return None };
    let mut v = Value::Object(m.clone());
    if !clean(&v) || !js_numbers(&mut v) {
        return None;
    }
    match v {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// Medusa's timestamps: JavaScript dates, whole milliseconds.
pub(crate) fn now() -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000))
}

/// The events of one workflow run: they share its group id.
pub(crate) struct Published {
    group: String,
    source: &'static str,
    events: Vec<Event>,
}

impl Published {
    pub(crate) fn new() -> Published {
        Published::of("customer")
    }

    /// The events of a workflow run whose module events come from `source` (`user`).
    pub(crate) fn of(source: &'static str) -> Published {
        Published {
            group: ulid::Ulid::new().to_string(),
            source,
            events: Vec::new(),
        }
    }

    /// A module's own event (`customer.customer-address.updated`).
    pub(crate) fn module(&mut self, name: &'static str, object: &str, action: &str, id: &str) {
        self.module_of(self.source, name, object, action, id);
    }

    /// An event of another module in the same workflow run (`auth.auth-identity.deleted`).
    pub(crate) fn module_of(
        &mut self,
        source: &str,
        name: &'static str,
        object: &str,
        action: &str,
        id: &str,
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

    /// A workflow's event (`customer.updated`).
    pub(crate) fn workflow(&mut self, name: &'static str, id: &str) {
        self.events.push(Event {
            name,
            data: json!({ "id": id }),
            metadata: [("eventGroupId".to_owned(), self.group.as_str().into())]
                .into_iter()
                .collect(),
            internal: false,
        });
    }

    pub(crate) async fn emit(self, events: &Events, what: &str) {
        if let Err(err) = events.emit(self.events).await {
            eprintln!("rustdusa: {what}, but its events were not published: {err}");
        }
    }
}

/// `refetchCustomer`: the customer shaped by `node`, `None` when the reader declines it or its
/// numbers would print differently.
async fn customer_json(
    db: &sqlx::PgPool,
    id: &str,
    node: &Node,
) -> Result<Option<Value>, sqlx::Error> {
    let found = Graph::new(db, "customer")
        .fetch("Customer", &[id.to_owned()], node)
        .await?;
    Ok(found
        .and_then(|mut list| list.pop())
        .and_then(|mut customer| js_numbers(&mut customer).then_some(customer)))
}

/// The answer after a write: the customer placed by `wrap`. When the reader declines it (it was
/// checked on the same fields before the write, so it should not), Medusa's own read of the
/// logged-in customer gives it; the write cannot be forwarded any more.
async fn answer(
    state: &Shared,
    parts: &Parts,
    id: &str,
    node: &Node,
    wrap: impl Fn(Value) -> Value,
) -> Result<Option<Response>, sqlx::Error> {
    if let Some(res) = customer_json(&state.db, id, node)
        .await?
        .and_then(|customer| reply(StatusCode::OK, wrap(customer)))
    {
        return Ok(Some(res));
    }
    let customer = medusa_me(state, parts).await;
    Ok(Some(
        customer
            .and_then(|customer| reply(StatusCode::OK, wrap(customer)))
            .unwrap_or_else(unknown_error),
    ))
}

/// `GET /store/customers/me` with the request's credentials and `fields`, from Medusa.
async fn medusa_me(state: &Shared, parts: &Parts) -> Option<Value> {
    let uri = match parts.uri.query() {
        Some(q) => format!("/store/customers/me?{q}"),
        None => "/store/customers/me".to_owned(),
    };
    let mut read = Request::new(Body::empty());
    *read.uri_mut() = uri.parse().ok()?;
    for name in ["x-publishable-api-key", "authorization"] {
        if let Some(v) = parts.headers.get(name) {
            read.headers_mut().insert(name, v.clone());
        }
    }
    let res = state.upstream.forward(read).await;
    if res.status() != StatusCode::OK {
        return None;
    }
    let bytes = axum::body::to_bytes(res.into_body(), 64 << 20).await.ok()?;
    serde_json::from_slice::<Value>(&bytes)
        .ok()?
        .get_mut("customer")
        .map(Value::take)
}

pub(crate) fn unknown_error() -> Response {
    medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({ "type": "unknown_error", "message": "An unknown error occurred." }),
    )
}

// ---------------------------------------------------------------------------------------------
// POST /store/customers

/// The body of `StoreCreateCustomer` this route takes: an email zod and Medusa accept the same,
/// strings for the rest, a metadata object.
struct NewCustomer {
    email: String,
    text: Vec<(&'static str, String)>,
    metadata: Option<Map<String, Value>>,
}

fn new_customer(body: &Map<String, Value>) -> Option<NewCustomer> {
    let email = cart_update::plain_email(body.get("email")?.as_str()?)?.to_owned();
    let mut text = Vec::new();
    let mut meta = None;
    for (key, value) in body {
        match key.as_str() {
            "email" => {}
            "metadata" => meta = Some(metadata(value)?),
            k => {
                let column = CUSTOMER_TEXT.into_iter().find(|c| *c == k)?;
                // `null` is left to Medusa (it writes the column as null, like a missing key).
                text.push((column, self::text(value)??));
            }
        }
    }
    Some(NewCustomer {
        email,
        text,
        metadata: meta,
    })
}

/// The claims of an actorless customer token: Medusa's `authenticate` with `allowUnregistered`.
fn registration(state: &Shared, headers: &HeaderMap) -> Option<String> {
    let claims = auth_routes::bearer_claims(headers, state.jwt_secret.as_deref())?;
    let actor_type = claims.get("actor_type")?.as_str()?;
    let identity = claims.get("auth_identity_id")?.as_str()?;
    let actor = claims.get("actor_id").map(|v| v.as_str());
    let mfa = claims.get("mfa_enabled");
    // A token with an actor gets the route's 400; MFA goes through Medusa's checks.
    let actorless = matches!(actor, None | Some(Some("")));
    let no_mfa = mfa.is_none_or(|v| v.is_null() || v == &Value::Bool(false));
    (actor_type == "customer" && !identity.is_empty() && actorless && no_mfa)
        .then(|| identity.to_owned())
}

async fn create_customer(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let (Some(identity), Some(new)) = (
        registration(state, &parts.headers),
        object_body(&parts.headers, body).and_then(|b| new_customer(&b)),
    ) else {
        return Ok(None);
    };
    let Some((events, node)) = prelude(state, parts).await else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    // `retrieveAuthIdentity` with its provider identities, the identity locked.
    let found: Option<(Option<Value>,)> = sqlx::query_as(
        "select app_metadata from auth_identity where id = $1 and deleted_at is null for update",
    )
    .bind(&identity)
    .fetch_optional(&mut *tx)
    .await?;
    // `retrieveAuthIdentity` of a missing (or deleted) identity, before anything is written.
    let Some((app_metadata,)) = found else {
        return Ok(Some(medusa_http::not_found(format!(
            "AuthIdentity with id: {identity} was not found"
        ))));
    };
    let providers: Vec<(String, String, Option<Value>, bool)> = sqlx::query_as(
        "select provider, entity_id, user_metadata, deleted_at is not null \
         from provider_identity where auth_identity_id = $1",
    )
    .bind(&identity)
    .fetch_all(&mut *tx)
    .await?;
    // One live `emailpass` identity whose email (trimmed, lower case) is the body's, and no email
    // in its user metadata: anything else is the workflow's 401 or a case left to Medusa.
    let [(provider, entity_id, user_metadata, false)] = providers.as_slice() else {
        return Ok(None);
    };
    let user_email = user_metadata
        .as_ref()
        .is_some_and(|m| !m.is_null() && m.get("email").is_some());
    if provider != "emailpass"
        || user_email
        || !entity_id.is_ascii()
        || !entity_id.trim().eq_ignore_ascii_case(&new.email)
    {
        return Ok(None);
    }
    // `listCustomers({ email })`: an account with this email is the workflow's 422; guests are
    // fine (the new customer is another row, the unique index is on email and has_account).
    let taken: bool = sqlx::query_scalar(
        "select exists(select 1 from customer where email = $1 and has_account \
         and deleted_at is null)",
    )
    .bind(&new.email)
    .fetch_one(&mut *tx)
    .await?;
    if taken {
        return Ok(Some(medusa_http::json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({
                "code": "invalid_request_error",
                "type": "duplicate_error",
                "message": "Customer with this email already has an account"
            }),
        )));
    }
    // `setAuthAppMetadataStep` throws when the key is defined at all (null included).
    let mut app = match app_metadata {
        None | Some(Value::Null) => Map::new(),
        Some(v) => match metadata(&v) {
            Some(m) => m,
            None => return Ok(None),
        },
    };
    if app.contains_key("customer_id") {
        return Ok(None);
    }

    let id = new_id("cus");
    let now = now();
    let column = |name: &str| {
        new.text
            .iter()
            .find(|(c, _)| *c == name)
            .map(|(_, v)| v.clone())
    };
    sqlx::query(
        "insert into customer (id, company_name, first_name, last_name, email, phone, \
           has_account, metadata, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $6, true, $7, $8, $8)",
    )
    .bind(&id)
    .bind(column("company_name"))
    .bind(column("first_name"))
    .bind(column("last_name"))
    .bind(&new.email)
    .bind(column("phone"))
    .bind(new.metadata.clone().map(Value::Object))
    .bind(now)
    .execute(&mut *tx)
    .await?;
    app.insert("customer_id".into(), id.clone().into());
    sqlx::query("update auth_identity set app_metadata = $2, updated_at = $3 where id = $1")
        .bind(&identity)
        .bind(Value::Object(app))
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut published = Published::new();
    published.module("customer.customer.created", "customer", "created", &id);
    published.workflow("customer.created", &id);
    published
        .emit(events, &format!("customer {id} created"))
        .await;

    match customer_json(&state.db, &id, &node).await? {
        Some(customer) => Ok(Some(
            reply(StatusCode::OK, json!({ "customer": customer })).unwrap_or_else(unknown_error),
        )),
        None => Ok(Some(unknown_error())),
    }
}

// ---------------------------------------------------------------------------------------------
// The logged-in customer

/// The logged-in customer, live, locked for this transaction, when the answer can be built for
/// it (checked before writing, on the same fields) and none of its addresses is soft deleted.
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
    Ok(customer_json(&state.db, id, node).await?.is_some())
}

/// The logged-in customer and the fields of the answer, for the `me` routes.
async fn me_prelude<'a>(state: &'a Shared, parts: &Parts) -> Option<(&'a Events, Node, String)> {
    let who = auth::bearer(&parts.headers, state.jwt_secret.as_deref(), "customer")?;
    let (events, node) = prelude(state, parts).await?;
    Some((events, node, who.actor_id))
}

/// A row's current value of a JSON column as the merge reads it: an object JavaScript would hold
/// the same (else the request goes to Medusa), or none.
pub(crate) fn stored_metadata(v: Option<Value>) -> Option<Option<Map<String, Value>>> {
    match v {
        None | Some(Value::Null) => Some(None),
        Some(v) => metadata(&v).map(Some),
    }
}

/// `mergeMetadata` of an update's non-empty metadata into the stored one.
pub(crate) fn merged(
    stored: &Option<Map<String, Value>>,
    new: &Map<String, Value>,
) -> Map<String, Value> {
    cart_update::merge(&stored.clone().unwrap_or_default(), new)
}

/// The metadata of an update body: a non-empty object (merged). `{}` and `null` are assigned
/// instead, and left to Medusa.
pub(crate) fn update_metadata(v: &Value) -> Option<Map<String, Value>> {
    metadata(v).filter(|m| !m.is_empty())
}

async fn update_customer(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(body) = object_body(&parts.headers, body) else {
        return Ok(None);
    };
    let mut text = Vec::new();
    let mut meta = None;
    for (key, value) in &body {
        if key == "metadata" {
            let Some(m) = update_metadata(value) else {
                return Ok(None);
            };
            meta = Some(m);
        } else {
            let (Some(column), Some(v)) = (
                CUSTOMER_TEXT.into_iter().find(|c| c == key),
                self::text(value),
            ) else {
                return Ok(None);
            };
            text.push((column, v));
        }
    }
    if body.is_empty() {
        return Ok(None);
    }
    let Some((events, node, id)) = me_prelude(state, parts).await else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    if !lock_customer(state, &mut tx, &id, &node).await? {
        return Ok(None);
    }
    let row = sqlx::query(
        "select company_name, first_name, last_name, phone, metadata from customer where id = $1",
    )
    .bind(&id)
    .fetch_one(&mut *tx)
    .await?;
    let mut columns: Vec<(&str, Option<String>)> = CUSTOMER_TEXT
        .into_iter()
        .map(|c| (c, row.get::<Option<String>, _>(c)))
        .collect();
    let Some(stored) = stored_metadata(row.get("metadata")) else {
        return Ok(None);
    };
    let mut changed = false;
    for (column, value) in text {
        let slot = columns
            .iter_mut()
            .find(|(c, _)| *c == column)
            .expect("known column");
        changed |= slot.1 != value;
        slot.1 = value;
    }
    let mut metadata = stored.clone();
    if let Some(new) = &meta {
        let m = merged(&stored, new);
        changed |= stored.as_ref() != Some(&m);
        metadata = Some(m);
    }
    // Nothing to write: the ORM finds no change and runs no UPDATE (`updated_at` stays), so the
    // module publishes nothing and the workflow publishes `customer.updated` alone (recorded:
    // `zzz-customer-writes-004-update-me-unchanged`).
    if !changed {
        drop(tx);
        let mut published = Published::new();
        published.workflow("customer.updated", &id);
        published
            .emit(events, &format!("customer {id} updated (no change)"))
            .await;
        return answer(state, parts, &id, &node, |c| json!({ "customer": c })).await;
    }
    let value = |name: &str| {
        columns
            .iter()
            .find(|(c, _)| *c == name)
            .and_then(|(_, v)| v.clone())
    };
    sqlx::query(
        "update customer set company_name = $2, first_name = $3, last_name = $4, phone = $5, \
           metadata = $6, updated_at = $7 where id = $1",
    )
    .bind(&id)
    .bind(value("company_name"))
    .bind(value("first_name"))
    .bind(value("last_name"))
    .bind(value("phone"))
    .bind(metadata.map(Value::Object))
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut published = Published::new();
    published.module("customer.customer.updated", "customer", "updated", &id);
    published.workflow("customer.updated", &id);
    published
        .emit(events, &format!("customer {id} updated"))
        .await;
    answer(state, parts, &id, &node, |c| json!({ "customer": c })).await
}

// ---------------------------------------------------------------------------------------------
// Addresses

/// The body of `StoreCreateCustomerAddress` (also the update's) this route takes.
#[derive(Default)]
pub(crate) struct AddressBody {
    pub(crate) text: Vec<(&'static str, Option<String>)>,
    pub(crate) flags: Vec<(&'static str, bool)>,
    /// `Some(None)`: `null`.
    pub(crate) metadata: Option<Option<Map<String, Value>>>,
}

impl AddressBody {
    pub(crate) fn flag(&self, name: &str) -> Option<bool> {
        self.flags.iter().find(|(f, _)| *f == name).map(|(_, v)| *v)
    }
}

pub(crate) fn address_body(body: &Map<String, Value>, update: bool) -> Option<AddressBody> {
    let mut out = AddressBody::default();
    for (key, value) in body {
        if key == "metadata" {
            out.metadata = Some(match value {
                Value::Null if !update => None,
                v if update => Some(update_metadata(v)?),
                v => Some(metadata(v)?),
            });
        } else if let Some(flag) = FLAGS.into_iter().find(|f| f == key) {
            out.flags.push((flag, value.as_bool()?));
        } else {
            let column = ADDRESS_TEXT.into_iter().find(|c| c == key)?;
            out.text.push((column, text(value)?));
        }
    }
    Some(out)
}

/// `maybeUnsetDefault{Shipping,Billing}AddressesStep`: for each flag the body sets to `true`,
/// every live address of the customer that has it gets `false` (one module event each). Returns
/// the addresses touched, per flag.
pub(crate) async fn unset_defaults(
    tx: &mut Transaction<'_, Postgres>,
    customer: &str,
    body: &AddressBody,
    published: &mut Published,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<(&'static str, Vec<String>)>, sqlx::Error> {
    let mut out = Vec::new();
    for flag in FLAGS {
        if body.flag(flag) != Some(true) {
            continue;
        }
        let ids: Vec<String> = sqlx::query_scalar(&format!(
            "update customer_address set {flag} = false, updated_at = $2 \
             where customer_id = $1 and {flag} and deleted_at is null returning id"
        ))
        .bind(customer)
        .bind(now)
        .fetch_all(&mut **tx)
        .await?;
        for id in &ids {
            published.module(
                "customer.customer-address.updated",
                "customer_address",
                "updated",
                id,
            );
        }
        out.push((flag, ids));
    }
    Ok(out)
}

async fn add_address(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(body) = object_body(&parts.headers, body).and_then(|b| address_body(&b, false)) else {
        return Ok(None);
    };
    let Some((events, node, customer)) = me_prelude(state, parts).await else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    if !lock_customer(state, &mut tx, &customer, &node).await? {
        return Ok(None);
    }
    let now = now();
    let mut published = Published::new();
    unset_defaults(&mut tx, &customer, &body, &mut published, now).await?;
    let id = insert_address(&mut tx, &customer, &body, now).await?;
    tx.commit().await?;

    published.module(
        "customer.customer-address.created",
        "customer_address",
        "created",
        &id,
    );
    published
        .emit(events, &format!("address {id} created"))
        .await;
    answer(state, parts, &customer, &node, |c| json!({ "customer": c })).await
}

/// `createCustomerAddresses`: the new address of `customer`, columns not in the body null and
/// the flags `false`. Returns its id.
pub(crate) async fn insert_address(
    tx: &mut Transaction<'_, Postgres>,
    customer: &str,
    body: &AddressBody,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<String, sqlx::Error> {
    let id = new_id("cuaddr");
    let value = |name: &str| {
        body.text
            .iter()
            .find(|(c, _)| *c == name)
            .and_then(|(_, v)| v.clone())
    };
    let sql = format!(
        "insert into customer_address (id, customer_id, {}, is_default_shipping, \
           is_default_billing, metadata, created_at, updated_at) \
         values ($1, $2, {}, $14, $15, $16, $17, $17)",
        ADDRESS_TEXT.join(", "),
        (3..14)
            .map(|n| format!("${n}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut q = sqlx::query(&sql).bind(&id).bind(customer);
    for column in ADDRESS_TEXT {
        q = q.bind(value(column));
    }
    q.bind(body.flag("is_default_shipping").unwrap_or(false))
        .bind(body.flag("is_default_billing").unwrap_or(false))
        .bind(body.metadata.clone().flatten().map(Value::Object))
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(id)
}

/// What [`write_address_update`] did.
pub(crate) enum AddressUpdate {
    /// No live address with that id belongs to the customer; nothing was written.
    Missing,
    /// The body changes nothing (and so nothing was unset): nothing was written.
    Unchanged,
    Written,
}

/// `updateCustomerAddressesWorkflow` on the address `id` of `customer`, inside `tx`: the unset
/// steps, then the update with the metadata merge and MikroORM's change detection. The events of
/// the unset steps are added to `published`; the address's own `.updated` is the caller's.
pub(crate) async fn write_address_update(
    tx: &mut Transaction<'_, Postgres>,
    customer: &str,
    id: &str,
    body: &AddressBody,
    published: &mut Published,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<AddressUpdate>, sqlx::Error> {
    let row = sqlx::query(&format!(
        "select {}, is_default_shipping, is_default_billing, metadata from customer_address \
         where id = $1 and customer_id = $2 and deleted_at is null",
        ADDRESS_TEXT.join(", ")
    ))
    .bind(id)
    .bind(customer)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Ok(Some(AddressUpdate::Missing));
    };
    let mut text: Vec<(&str, Option<String>)> = ADDRESS_TEXT
        .into_iter()
        .map(|c| (c, row.get::<Option<String>, _>(c)))
        .collect();
    let mut flags: Vec<(&str, bool)> = FLAGS
        .into_iter()
        .map(|f| (f, row.get::<bool, _>(f)))
        .collect();
    let Some(stored) = stored_metadata(row.get("metadata")) else {
        return Ok(None);
    };

    // The unset steps run first and may clear the flag on this very address: the update then
    // sets it again, a change of its own.
    for (flag, ids) in unset_defaults(tx, customer, body, published, now).await? {
        if ids.iter().any(|a| a == id) {
            flags.iter_mut().find(|(f, _)| *f == flag).expect("flag").1 = false;
        }
    }
    let mut changed = false;
    for (column, value) in &body.text {
        let slot = text
            .iter_mut()
            .find(|(c, _)| c == column)
            .expect("known column");
        changed |= &slot.1 != value;
        slot.1 = value.clone();
    }
    for (flag, value) in &body.flags {
        let slot = flags.iter_mut().find(|(f, _)| f == flag).expect("flag");
        changed |= slot.1 != *value;
        slot.1 = *value;
    }
    let mut metadata = stored.clone();
    if let Some(Some(new)) = &body.metadata {
        let m = merged(&stored, new);
        changed |= stored.as_ref() != Some(&m);
        metadata = Some(m);
    }
    if !changed {
        return Ok(Some(AddressUpdate::Unchanged));
    }
    let sets = ADDRESS_TEXT
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{c} = ${}", i + 2))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "update customer_address set {sets}, is_default_shipping = $13, is_default_billing = $14, \
           metadata = $15, updated_at = $16 where id = $1"
    );
    let mut q = sqlx::query(&sql).bind(id);
    for (_, value) in &text {
        q = q.bind(value.clone());
    }
    q.bind(flags[0].1)
        .bind(flags[1].1)
        .bind(metadata.map(Value::Object))
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(Some(AddressUpdate::Written))
}

async fn update_address(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(body) = object_body(&parts.headers, body).and_then(|b| address_body(&b, true)) else {
        return Ok(None);
    };
    if !is_id(id) {
        return Ok(None);
    }
    let Some((events, node, customer)) = me_prelude(state, parts).await else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    if !lock_customer(state, &mut tx, &customer, &node).await? {
        return Ok(None);
    }
    // `validateCustomerAddress`: another customer's address is not found either.
    let now = now();
    let mut published = Published::new();
    match write_address_update(&mut tx, &customer, id, &body, &mut published, now).await? {
        None => return Ok(None),
        Some(AddressUpdate::Missing) => {
            return Ok(Some(medusa_http::not_found(format!(
                "Address with id: {id} was not found"
            ))));
        }
        // Nothing changes (and so nothing was unset): Medusa writes and publishes nothing.
        Some(AddressUpdate::Unchanged) => return Ok(None),
        Some(AddressUpdate::Written) => {}
    }
    tx.commit().await?;

    published.module(
        "customer.customer-address.updated",
        "customer_address",
        "updated",
        id,
    );
    published
        .emit(events, &format!("address {id} updated"))
        .await;
    answer(state, parts, &customer, &node, |c| json!({ "customer": c })).await
}

async fn delete_address(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !body.is_empty() || !is_id(id) {
        return Ok(None);
    }
    let Some((events, node, customer)) = me_prelude(state, parts).await else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    if !lock_customer(state, &mut tx, &customer, &node).await? {
        return Ok(None);
    }
    let deleted = sqlx::query(
        "delete from customer_address where id = $1 and customer_id = $2 and deleted_at is null",
    )
    .bind(id)
    .bind(&customer)
    .execute(&mut *tx)
    .await?;
    if deleted.rows_affected() == 0 {
        return Ok(Some(medusa_http::not_found(format!(
            "Address with id: {id} was not found"
        ))));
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
        .emit(events, &format!("address {id} deleted"))
        .await;
    // Medusa's answer carries the customer's id as `id`, not the address's.
    let customer_id = customer.clone();
    answer(
        state,
        parts,
        &customer,
        &node,
        move |c| json!({ "id": customer_id, "object": "address", "deleted": true, "parent": c }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn customer_bodies() {
        let body = |s: &str| serde_json::from_str::<Map<String, Value>>(s).unwrap();
        let ok = new_customer(&body(
            r#"{"email":"a@b.co","first_name":"A","metadata":{"t":2.0,"n":{"x":[1,"y"]}}}"#,
        ))
        .unwrap();
        assert_eq!(ok.email, "a@b.co");
        assert_eq!(
            Value::Object(ok.metadata.unwrap()).to_string(),
            r#"{"t":2,"n":{"x":[1,"y"]}}"#
        );
        for bad in [
            r#"{"first_name":"A"}"#,
            r#"{"email":"nope"}"#,
            r#"{"email":"a@b.co","first_name":null}"#,
            r#"{"email":"a@b.co","password":"x"}"#,
            r#"{"email":"a@b.co","metadata":{"__proto__":{}}}"#,
            r#"{"email":"a@b.co","metadata":{"a":1e300}}"#,
            r#"{"email":"a@b.co","metadata":{"a":"\u0000"}}"#,
            r#"{"email":"a@b.co","metadata":[]}"#,
            r#"{"email":"a@b.co","phone":5}"#,
        ] {
            assert!(new_customer(&body(bad)).is_none(), "{bad}");
        }
    }

    #[test]
    fn address_bodies() {
        let body = |s: &str| serde_json::from_str::<Map<String, Value>>(s).unwrap();
        let b = address_body(&body(r#"{"city":null,"is_default_billing":true}"#), true).unwrap();
        assert_eq!(b.flag("is_default_billing"), Some(true));
        assert_eq!(b.flag("is_default_shipping"), None);
        assert!(address_body(&body(r#"{"metadata":null}"#), false).is_some());
        for bad in [
            r#"{"metadata":null}"#,
            r#"{"metadata":{}}"#,
            r#"{"is_default_billing":"yes"}"#,
            r#"{"customer_id":"cus_1"}"#,
        ] {
            assert!(address_body(&body(bad), true).is_none(), "{bad}");
        }
    }
}
