//! The refusals of the Store API cart routes, as Medusa 2.23 answers them: what each route
//! answers when the request fails before anything is written. See `rust/research/cart-depth.md`.
//!
//! The cart routes answer their own success cases (`carts.rs`, `cart_items.rs`,
//! `cart_update.rs`, ...). When one of them declines, [`or_refuse`] asks this module whether
//! Medusa would refuse the request, in Medusa's own order:
//!
//! 1. the body parser (only a JSON object or array, or no body, is taken here);
//! 2. `ensurePublishableApiKeyMiddleware` on every `/store` route: no `x-publishable-api-key`
//!    is `400 not_allowed`; a key this port does not find live and linked goes to Medusa;
//! 3. the store's `authenticate` (a session, MFA or a token this port does not read go to
//!    Medusa), and on `POST /store/carts/:id/customer` its strict `authenticate`: no credentials
//!    at all is `401 { message: "Unauthorized" }`;
//! 4. `validateAndTransformBody` with the route's zod schema ([`zod`]: `Invalid request: ...`),
//!    then `validateAndTransformQuery` (`createSelectParams`: only `fields`);
//! 5. the workflow's own checks, in its step order, read under the cart's lock as the workflow
//!    takes it ([`crate::locking::hold`], ADR-020): a missing cart, a completed cart, a missing
//!    line item, an unpublished or missing variant, stock, a promotion code, a shipping option,
//!    a shipping country, payment sessions.
//!
//! Each check answers only what was read in Medusa's source and recorded; anything else (two
//! errors whose order depends on rows without an ORDER BY, a step that could write before it
//! fails, a value this port cannot print as JavaScript would) goes to Medusa as before.

use super::{cart_actor, is_id, or_forward, plain_query, valid_publishable_key};
use crate::{Shared, decimal::Dec, medusa_http};
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

/// The cart route a refusal is asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Route {
    /// `POST /store/carts`.
    Create,
    /// `POST /store/carts/:id`.
    Update,
    /// `POST /store/carts/:id/customer`.
    Customer,
    /// `POST /store/carts/:id/taxes`.
    Taxes,
    /// `POST /store/carts/:id/line-items`.
    AddItem,
    /// `POST` and `DELETE /store/carts/:id/line-items/:line_id`.
    LineItem,
    /// `POST /store/carts/:id/shipping-methods`.
    ShippingMethods,
    /// `POST` and `DELETE /store/carts/:id/promotions`.
    Promotions,
    /// `POST /store/carts/:id/complete`.
    Complete,
    /// `POST /store/payment-collections`.
    CreateCollection,
    /// `POST /store/payment-collections/:id/payment-sessions`.
    CreateSession,
    /// `POST /store/payment-collections/:id/payment-sessions/:session_id`.
    UpdateSession,
}

/// Sends the route's answer; when the route declined (`Ok(None)`), Medusa's refusal of the
/// request when this module knows it, or else the request forwarded to Medusa.
pub async fn or_refuse(
    state: &Shared,
    route: Route,
    req: Request<Body>,
    what: &str,
    answer: Result<Option<Response>, sqlx::Error>,
) -> Response {
    match answer {
        Ok(Some(res)) => res,
        Ok(None) => {
            let (parts, body) = req.into_parts();
            let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
                return medusa_http::json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "type": "invalid_data", "message": "request body could not be read" }),
                );
            };
            let refused = refusal(
                state,
                route,
                &parts.method,
                &parts.uri,
                &parts.headers,
                &bytes,
            );
            match refused.await {
                Ok(Some(res)) => res,
                Ok(None) => {
                    state
                        .upstream
                        .forward(Request::from_parts(parts, Body::from(bytes)))
                        .await
                }
                Err(err) => {
                    eprintln!("rustdusa: {what} (refusal): {err}");
                    state
                        .upstream
                        .forward(Request::from_parts(parts, Body::from(bytes)))
                        .await
                }
            }
        }
        Err(err) => or_forward(state, req, what, Err(err)).await,
    }
}

/// A Medusa error answer: `{ type, message }` (and `code` first when there is one).
fn error(status: StatusCode, kind: &str, message: &str) -> Response {
    medusa_http::json(status, &json!({ "type": kind, "message": message }))
}

fn invalid(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_data", message)
}

fn not_allowed(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, "not_allowed", message)
}

fn not_found(message: &str) -> Response {
    error(StatusCode::NOT_FOUND, "not_found", message)
}

/// Medusa's answer to an error that is not a `MedusaError` (a `TypeError` in a step).
fn unknown_error() -> Response {
    medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({
            "code": "unknown_error",
            "type": "unknown_error",
            "message": "An unknown error occurred."
        }),
    )
}

fn insufficient_inventory() -> Response {
    medusa_http::json(
        StatusCode::BAD_REQUEST,
        &json!({
            "code": "insufficient_inventory",
            "type": "not_allowed",
            "message": "Some variant does not have the required inventory"
        }),
    )
}

/// `useQueryGraphStep` / `useRemoteQueryStep` with `throwIfKeyNotFound` on a cart.
fn cart_not_found(id: &str) -> Response {
    not_found(&format!("Cart id not found: {id}"))
}

/// `validateCartStep`.
fn completed(id: &str) -> Response {
    invalid(&format!("Cart {id} is already completed."))
}

/// The body as Express's JSON parser leaves it: `None` (no body: `{}` for the routes) or the
/// parsed value. `Err(())` for what this port does not take (another content type, invalid
/// JSON, a top-level value that is not an object or an array).
fn parsed_body(headers: &HeaderMap, body: &[u8]) -> Result<Option<Value>, ()> {
    if body.is_empty() {
        return Ok(None);
    }
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    match serde_json::from_slice::<Value>(body) {
        Ok(v @ (Value::Object(_) | Value::Array(_))) if json => Ok(Some(v)),
        _ => Err(()),
    }
}

/// Who asks, as the `/store` routes' `authenticate` (`allowUnauthenticated`) sees it.
enum Who {
    Anonymous,
    Customer(String),
}

/// What every refusal needs before the route's own checks. `Err(Some(answer))` is Medusa's
/// answer at this point (no publishable key); `Err(None)` sends the request to Medusa.
async fn preflight(
    state: &Shared,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(Option<Value>, Who), Option<Response>> {
    if !state.ported || medusa_http::needs_medusa(headers) || headers.contains_key(header::COOKIE) {
        return Err(None);
    }
    let body = parsed_body(headers, body).map_err(|()| None)?;
    // `ensurePublishableApiKeyMiddleware`: `isPresent` of the header.
    let key = headers
        .get("x-publishable-api-key")
        .map(|v| v.to_str().map(str::is_empty));
    match key {
        None | Some(Ok(true)) => {
            return Err(Some(not_allowed(
                "Publishable API key required in the request header: x-publishable-api-key. \
                 You can manage your keys in settings in the dashboard.",
            )));
        }
        Some(Err(_)) => return Err(None),
        Some(Ok(false)) => {}
    }
    if !valid_publishable_key(&state.db, headers).await {
        return Err(None);
    }
    let who = match cart_actor::actor(headers, state.jwt_secret.as_deref()) {
        Some(cart_actor::Actor::Anonymous) => Who::Anonymous,
        Some(cart_actor::Actor::Customer(id)) => Who::Customer(id),
        None => return Err(None),
    };
    Ok((body, who))
}

/// `validateAndTransformQuery` with `createSelectParams()` (`{ fields?: string }`, strict):
/// `Ok(())` when it passes, the 400 of an unknown key, or `Err(None)` for what is left to
/// Medusa (repeated keys, brackets, several unknown keys whose order a map loses).
fn query_check(query: Option<&str>) -> Result<(), Option<Response>> {
    let q = plain_query(query).ok_or(None)?;
    let unknown: Vec<&String> = q.keys().filter(|k| k.as_str() != "fields").collect();
    match unknown.as_slice() {
        [] => Ok(()),
        [key] => Err(Some(invalid(&format!(
            "Invalid request: Unrecognized fields: '{key}'"
        )))),
        _ => Err(None),
    }
}

/// The ids of the path, after its fixed prefix: `/store/carts/<id>/line-items/<line>` gives
/// `[<id>, "line-items", <line>]`. Only ids as Medusa makes them are taken (no decoding).
fn segments<'a>(path: &'a str, prefix: &str) -> Option<Vec<&'a str>> {
    let rest = path.strip_prefix(prefix)?;
    let parts: Vec<&str> = if rest.is_empty() {
        Vec::new()
    } else {
        rest.strip_prefix('/')?.split('/').collect()
    };
    parts
        .iter()
        .all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .then_some(parts)
}

async fn refusal(
    state: &Shared,
    route: Route,
    method: &Method,
    uri: &axum::http::Uri,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let (path, query) = (uri.path(), uri.query());
    let prefix = match route {
        Route::CreateCollection | Route::CreateSession | Route::UpdateSession => {
            "/store/payment-collections"
        }
        _ => "/store/carts",
    };
    let Some(ids) = segments(path, prefix) else {
        return Ok(None);
    };
    let (body, who) = match preflight(state, headers, body).await {
        Ok(v) => v,
        Err(answer) => return Ok(answer),
    };
    let cart_id = ids.first().copied().filter(|id| is_id(id));
    match (route, cart_id) {
        (Route::Create, None) => create(state, headers, &body, &who, query).await,
        (Route::Update, Some(id)) => update(state, id, &body, query).await,
        (Route::Customer, Some(id)) => customer(state, id, headers, &body, &who, query).await,
        (Route::Taxes, Some(id)) => taxes(state, id, &body, query).await,
        (Route::AddItem, Some(id)) => add_item(state, id, &body, query).await,
        (Route::LineItem, Some(id)) => match ids.get(2).copied().filter(|l| is_id(l)) {
            Some(line) if *method == Method::POST => {
                update_item(state, id, line, &body, query).await
            }
            Some(line) if *method == Method::DELETE && body.is_none() => {
                delete_item(state, id, line, query).await
            }
            _ => Ok(None),
        },
        (Route::ShippingMethods, Some(id)) => shipping_methods(state, id, &body, query).await,
        (Route::Promotions, Some(id)) => promotions(state, id, method, &body, query).await,
        (Route::Complete, Some(id)) => complete(state, id, query).await,
        (Route::CreateCollection, None) => create_collection(state, &body, query).await,
        (Route::CreateSession, Some(id)) => create_session(state, id, &body, &who, query).await,
        (Route::UpdateSession, Some(_)) => update_session(&body, query),
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------------------------
// The zod schemas of the routes' bodies.

/// A zod object schema as `validateAndTransformBody` runs it (`zodValidator`: made strict, at
/// most three issues joined by `; `, the messages of `formatError`). A field's check answers
/// `Ok(None)` when the value passes, `Ok(Some(message))` for its issue, and `Err(())` for one
/// this port does not write (the request then goes to Medusa).
pub(crate) mod zod {
    use serde_json::{Map, Value};

    pub type Check = fn(&str, Option<&Value>) -> Result<Option<String>, ()>;

    /// How a template literal prints a received value, for the values written here.
    pub fn printed(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Bool(b) => Some(b.to_string()),
            Value::Null => Some("null".into()),
            Value::Object(_) => Some("[object Object]".into()),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    return (i.unsigned_abs() <= 1 << 53).then(|| i.to_string());
                }
                let f = n.as_f64()?;
                // Rust's shortest form is JavaScript's between 1e-6 and 1e21.
                (f.fract() != 0.0 && f.abs() >= 1e-6 && f.abs() < 1e21).then(|| f.to_string())
            }
            Value::Array(_) => None,
        }
    }

    pub fn wrong_type(expected: &str, name: &str, v: &Value) -> Result<Option<String>, ()> {
        let got = printed(v).ok_or(())?;
        Ok(Some(format!(
            "Expected type: '{expected}' for field '{name}', got: '{got}'"
        )))
    }

    pub fn required(name: &str) -> Result<Option<String>, ()> {
        Ok(Some(format!("Field '{name}' is required")))
    }

    fn too_small(name: &str, min: i64) -> Result<Option<String>, ()> {
        Ok(Some(format!(
            "Value for field '{name}' too small, expected at least: '{min}'"
        )))
    }

    /// `z.string()`.
    pub fn string(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        match v {
            None => required(name),
            Some(Value::String(_)) => Ok(None),
            Some(v) => wrong_type("string", name, v),
        }
    }

    /// `z.string().optional()`.
    pub fn string_optional(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        match v {
            None => Ok(None),
            v => string(name, v),
        }
    }

    /// `z.string().nullish()`.
    pub fn string_nullish(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        match v {
            None | Some(Value::Null) => Ok(None),
            v => string(name, v),
        }
    }

    fn number(
        name: &str,
        v: Option<&Value>,
        min: f64,
        inclusive: bool,
    ) -> Result<Option<String>, ()> {
        match v {
            None => required(name),
            Some(Value::Number(n)) => {
                let f = n.as_f64().ok_or(())?;
                let small = if inclusive { f < min } else { f <= min };
                if small {
                    too_small(name, min as i64)
                } else {
                    Ok(None)
                }
            }
            Some(v) => wrong_type("number", name, v),
        }
    }

    /// `z.number().gt(0)`.
    pub fn positive(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        number(name, v, 0.0, false)
    }

    /// `z.number().gte(0)`.
    pub fn non_negative(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        number(name, v, 0.0, true)
    }

    /// `z.record(z.string(), z.unknown())`.
    pub fn record(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        match v {
            None => required(name),
            Some(Value::Object(_)) => Ok(None),
            Some(Value::Array(_)) => Err(()),
            Some(v) => wrong_type("record", name, v),
        }
    }

    /// `z.record(z.string(), z.unknown()).optional()`.
    pub fn record_optional(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        match v {
            None => Ok(None),
            v => record(name, v),
        }
    }

    /// `z.record(z.string(), z.unknown()).nullish()`.
    pub fn record_nullish(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        match v {
            None | Some(Value::Null) => Ok(None),
            v => record(name, v),
        }
    }

    /// `z.array(z.string())`; an element of another type is not written here.
    pub fn strings(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        match v {
            None => required(name),
            Some(Value::Array(a)) if a.iter().all(Value::is_string) => Ok(None),
            Some(Value::Array(_)) => Err(()),
            Some(v) => wrong_type("array", name, v),
        }
    }

    /// `z.array(z.string()).optional()`.
    pub fn strings_optional(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        match v {
            None => Ok(None),
            v => strings(name, v),
        }
    }

    /// `z.string().email().nullish()`: an address the email check surely refuses (no `@`, or
    /// white space) is `Invalid email address`; one every validator takes passes; anything in
    /// between goes to Medusa.
    pub fn email_nullish(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        match v {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => {
                if !s.contains('@') || s.chars().any(char::is_whitespace) {
                    Ok(Some("Invalid email address".into()))
                } else if crate::store::cart_update::plain_email(s).is_some() {
                    Ok(None)
                } else {
                    Err(())
                }
            }
            Some(v) => wrong_type("string", name, v),
        }
    }

    /// `AddressPayload` (strict, every field `z.string().nullish()` and `metadata` a nullish
    /// record), with `id: z.string().optional()` when `with_id`: only an address whose inner
    /// fields all pass is taken; an inner issue (its path) is not written here.
    fn address(name: &str, v: Option<&Value>, with_id: bool) -> Result<Option<String>, ()> {
        const TEXT: [&str; 10] = [
            "first_name",
            "last_name",
            "phone",
            "company",
            "address_1",
            "address_2",
            "city",
            "country_code",
            "province",
            "postal_code",
        ];
        match v {
            None => Ok(None),
            Some(Value::Object(m)) => {
                let fine = m.iter().all(|(k, v)| match (k.as_str(), v) {
                    ("metadata", Value::Null | Value::Object(_)) => true,
                    ("id", Value::String(_)) => with_id,
                    (k, Value::Null | Value::String(_)) => TEXT.contains(&k),
                    _ => false,
                });
                if fine { Ok(None) } else { Err(()) }
            }
            Some(v) => wrong_type("object", name, v),
        }
    }

    /// `StoreCartUpsertAddress.optional()`.
    pub fn cart_address(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        address(name, v, true)
    }

    /// `z.union([AddressPayload, z.string()]).optional()` is not written here but for its
    /// passing values.
    pub fn address_or_string(name: &str, v: Option<&Value>) -> Result<Option<String>, ()> {
        match v {
            None | Some(Value::String(_)) => Ok(None),
            Some(Value::Object(_)) => address(name, v, false).and_then(|i| match i {
                None => Ok(None),
                Some(_) => Err(()),
            }),
            Some(_) => Err(()),
        }
    }

    /// The issues of a strict object: each field's in the schema's order, then the unknown
    /// keys in the body's order. `Ok(None)` when it passes, the message of the 400 otherwise.
    pub fn check(
        body: &Map<String, Value>,
        schema: &[(&str, Check)],
    ) -> Result<Option<String>, ()> {
        let mut issues = Vec::new();
        for (name, check) in schema {
            if let Some(issue) = check(name, body.get(*name))? {
                issues.push(issue);
            }
        }
        let unknown: Vec<&str> = body
            .keys()
            .map(String::as_str)
            .filter(|k| !schema.iter().any(|(name, _)| name == k))
            .collect();
        if !unknown.is_empty() {
            issues.push(format!("Unrecognized fields: '{}'", unknown.join(", ")));
        }
        if issues.is_empty() {
            return Ok(None);
        }
        issues.truncate(3);
        Ok(Some(format!("Invalid request: {}", issues.join("; "))))
    }
}

/// The route's body check, then the query's: `Ok(map)` when both pass, `Err(answer)` for the
/// 400 of either or `Err(None)` to forward. A missing body is `{}`; an array is not an object.
fn validated<'a>(
    body: &'a Option<Value>,
    schema: &[(&str, zod::Check)],
    query: Option<&str>,
) -> Result<std::borrow::Cow<'a, Map<String, Value>>, Option<Response>> {
    let map = match body {
        None => std::borrow::Cow::Owned(Map::new()),
        Some(Value::Object(m)) => std::borrow::Cow::Borrowed(m),
        Some(_) => return Err(None),
    };
    match zod::check(&map, schema) {
        Err(()) => return Err(None),
        Ok(Some(message)) => return Err(Some(invalid(&message))),
        Ok(None) => {}
    }
    query_check(query)?;
    Ok(map)
}

/// Runs `$work` holding the cart's lock as the workflow holds it.
macro_rules! locked {
    ($state:expr, $key:expr, $wait:expr, $work:expr) => {
        crate::locking::hold(&$state.locking, $key, $wait, $work).await
    };
}

const ADD_ITEM: &[(&str, zod::Check)] = &[
    ("variant_id", zod::string),
    ("quantity", zod::positive),
    ("metadata", zod::record_nullish),
];
const UPDATE_ITEM: &[(&str, zod::Check)] = &[
    ("quantity", zod::non_negative),
    ("metadata", zod::record_nullish),
];
const UPDATE_CART: &[(&str, zod::Check)] = &[
    ("region_id", zod::string_optional),
    ("email", zod::email_nullish),
    ("billing_address", zod::cart_address),
    ("shipping_address", zod::cart_address),
    ("sales_channel_id", zod::string_nullish),
    ("metadata", zod::record_nullish),
    ("promo_codes", zod::strings_optional),
    ("locale", zod::string_nullish),
    ("additional_data", zod::record_nullish),
];
const SELECT_PARAMS: &[(&str, zod::Check)] = &[("fields", zod::string_optional)];
const PROMO_CODES: &[(&str, zod::Check)] = &[("promo_codes", zod::strings)];
const CREATE_COLLECTION: &[(&str, zod::Check)] = &[("cart_id", zod::string)];
const CREATE_SESSION: &[(&str, zod::Check)] =
    &[("provider_id", zod::string), ("data", zod::record_optional)];
const UPDATE_SESSION: &[(&str, zod::Check)] = &[("client_data", zod::record)];
const CUSTOMER: &[(&str, zod::Check)] = &[];

/// The `items` of `CreateCart`: `z.array(ItemSchema).optional()`, each item an object of
/// `ADD_ITEM` (not strict: unknown keys are dropped). The first item issue, with its path
/// (`items, 0, quantity`), when there is exactly one.
fn items_issue(v: Option<&Value>) -> Result<Option<String>, ()> {
    let items = match v {
        None => return Ok(None),
        Some(Value::Array(a)) => a,
        Some(_) => return Err(()),
    };
    let mut issues = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let Value::Object(item) = item else {
            return Err(());
        };
        for (name, check) in ADD_ITEM {
            if let Some(issue) = check(name, item.get(*name))? {
                // Only the bound of a number is written with its path here.
                let path = format!("items, {i}, {name}");
                if !issue.starts_with(&format!("Value for field '{name}'")) {
                    return Err(());
                }
                issues.push(issue.replacen(&format!("'{name}'"), &format!("'{path}'"), 1));
            }
        }
    }
    match issues.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        _ => Err(()),
    }
}

const CREATE_CART: &[(&str, zod::Check)] = &[
    ("region_id", zod::string_nullish),
    ("shipping_address", zod::address_or_string),
    ("billing_address", zod::address_or_string),
    ("email", zod::email_nullish),
    ("currency_code", zod::string_nullish),
    ("items", |_, v| items_issue(v)),
    ("sales_channel_id", zod::string_nullish),
    ("promo_codes", zod::strings_optional),
    ("metadata", zod::record_nullish),
    ("locale", zod::string_nullish),
    ("additional_data", zod::record_nullish),
];

// ---------------------------------------------------------------------------------------------
// What the workflows read of a cart.

struct Cart {
    completed: bool,
    region_id: Option<String>,
    currency: String,
    channel: Option<String>,
    customer_id: Option<String>,
    /// The live shipping address's country (`None` without an address).
    shipping_country: Option<Option<String>>,
}

async fn cart(db: &PgPool, id: &str) -> Result<Option<Cart>, sqlx::Error> {
    let row = sqlx::query(
        "select c.completed_at is not null as completed, c.region_id, c.currency_code, \
           c.sales_channel_id, c.customer_id, a.id is not null as has_address, a.country_code \
         from cart c left join cart_address a on a.id = c.shipping_address_id \
           and a.deleted_at is null \
         where c.id = $1 and c.deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|r| Cart {
        completed: r.get("completed"),
        region_id: r.get("region_id"),
        currency: r.get("currency_code"),
        channel: r.get("sales_channel_id"),
        customer_id: r.get("customer_id"),
        shipping_country: r
            .get::<bool, _>("has_address")
            .then(|| r.get("country_code")),
    }))
}

/// Whether the live sales channel `id` exists and is enabled (`findSalesChannelStep`).
async fn channel_enabled(db: &PgPool, id: &str) -> Result<bool, sqlx::Error> {
    let found: Option<bool> = sqlx::query_scalar(
        "select not is_disabled from sales_channel where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(found == Some(true))
}

async fn customer_exists(db: &PgPool, id: &str) -> Result<bool, sqlx::Error> {
    let found: Option<i32> =
        sqlx::query_scalar("select 1 from customer where id = $1 and deleted_at is null")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(found.is_some())
}

/// What `getVariantsAndItemsWithPrices` finds of a variant: missing (or deleted), the product
/// not published (with a live price set, so `validateVariantPriceSets` passes first), or
/// published. `None` for a variant without a price set (another error first).
enum Variant {
    Missing,
    Unpublished,
    Published {
        manage_inventory: bool,
        allow_backorder: bool,
    },
}

async fn variant(db: &PgPool, id: &str) -> Result<Option<Variant>, sqlx::Error> {
    let row = sqlx::query(
        "select v.manage_inventory, v.allow_backorder, \
           coalesce(p.status = 'published', false) as published, \
           exists(select 1 from product_variant_price_set l \
             join price_set s on s.id = l.price_set_id and s.deleted_at is null \
             where l.variant_id = v.id and l.deleted_at is null) as priced \
         from product_variant v \
         left join product p on p.id = v.product_id and p.deleted_at is null \
         where v.id = $1 and v.deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        None => Some(Variant::Missing),
        Some(r) if !r.get::<bool, _>("priced") => None,
        Some(r) if !r.get::<bool, _>("published") => Some(Variant::Unpublished),
        Some(r) => Some(Variant::Published {
            manage_inventory: r.get("manage_inventory"),
            allow_backorder: r.get("allow_backorder"),
        }),
    })
}

fn not_published(ids: &[&str]) -> Response {
    invalid(&format!(
        "Variants {} do not exist or belong to a product that is not published",
        ids.join(", ")
    ))
}

/// `confirmVariantInventoryWorkflow` for a managed variant without backorders: `Some(true)`
/// when the stock at the sales channel's locations covers `quantity` of every inventory item,
/// `Some(false)` when it does not (`Some variant does not have the required inventory`),
/// `None` for the other errors of `prepareConfirmInventoryInput` (no inventory item, no level
/// at a location of the channel), left to Medusa.
async fn stock_covers(
    db: &PgPool,
    variant_id: &str,
    channel: &str,
    quantity: i64,
) -> Result<Option<bool>, sqlx::Error> {
    let rows = sqlx::query(
        "select coalesce((select sum(lv.stocked_quantity - lv.reserved_quantity) \
             from inventory_level lv \
             join stock_location s on s.id = lv.location_id and s.deleted_at is null \
             join sales_channel_stock_location c on c.stock_location_id = s.id \
               and c.deleted_at is null and c.sales_channel_id = $2 \
             where lv.inventory_item_id = i.id and lv.deleted_at is null), 0) \
             >= l.required_quantity * $3::numeric as enough, \
           exists(select 1 from inventory_level lv \
             join stock_location s on s.id = lv.location_id and s.deleted_at is null \
             join sales_channel_stock_location c on c.stock_location_id = s.id \
               and c.deleted_at is null and c.sales_channel_id = $2 \
             join sales_channel sc on sc.id = c.sales_channel_id and sc.deleted_at is null \
             where lv.inventory_item_id = i.id and lv.deleted_at is null) as located \
         from product_variant_inventory_item l \
         join inventory_item i on i.id = l.inventory_item_id and i.deleted_at is null \
         where l.variant_id = $1 and l.deleted_at is null",
    )
    .bind(variant_id)
    .bind(channel)
    .bind(quantity)
    .fetch_all(db)
    .await?;
    if rows.is_empty() || !rows.iter().any(|r| r.get::<bool, _>("located")) {
        return Ok(None);
    }
    Ok(Some(rows.iter().all(|r| r.get::<bool, _>("enough"))))
}

/// A whole quantity written as one, within what the stock math here takes.
fn whole(v: Option<&Value>) -> Option<i64> {
    v?.as_i64().filter(|q| (1..=1_000_000_000).contains(q))
}

/// The pricing, variant and stock checks of `addToCartWorkflow` and `createCartWorkflow` for
/// one item of `variant_id` priced for `priced` and stock-checked for `stocked`: Medusa's 400,
/// `Ok(None)` when the item passes them all or for anything not decided here.
async fn item_refusal(
    db: &PgPool,
    variant_id: &str,
    currency: &str,
    channel: &str,
    quantity: i64,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(Variant::Published {
        manage_inventory,
        allow_backorder,
    }) = variant(db, variant_id).await?
    else {
        return Ok(None);
    };
    // `getVariantPriceSetsStep` and `prepareVariantsAndItemsWithPricesStep`: a variant with
    // one plain price in the currency is priced; any other pricing is left to Medusa.
    let mut tx = db.begin().await?;
    let priced = super::cart_items::plain_price(&mut tx, variant_id, currency, quantity).await?;
    drop(tx);
    if priced.is_none() || !manage_inventory || allow_backorder {
        return Ok(None);
    }
    Ok(
        match stock_covers(db, variant_id, channel, quantity).await? {
            Some(false) => Some(insufficient_inventory()),
            _ => None,
        },
    )
}

// ---------------------------------------------------------------------------------------------
// The routes.

/// `POST /store/carts/:id/line-items` (`addToCartWorkflow`).
async fn add_item(
    state: &Shared,
    id: &str,
    body: &Option<Value>,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    let item = match validated(body, ADD_ITEM, query) {
        Ok(item) => item.into_owned(),
        Err(answer) => return Ok(answer),
    };
    let db = &state.db;
    let work = async {
        let Some(cart) = cart(db, id).await? else {
            return Ok(Some(cart_not_found(id)));
        };
        if cart.completed {
            return Ok(Some(completed(id)));
        }
        let variant_id = item
            .get("variant_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match variant(db, variant_id).await? {
            Some(Variant::Missing | Variant::Unpublished) => {
                return Ok(Some(not_published(&[variant_id])));
            }
            Some(Variant::Published { .. }) => {}
            None => return Ok(None),
        }
        // `findMatchingLineItem` for a body without metadata: the cart's items of the variant
        // without a custom price or metadata. With one, the stock is checked for the sum.
        let (Some(quantity), Some(channel), true) = (
            whole(item.get("quantity")),
            cart.channel.as_deref(),
            item.get("metadata").is_none_or(|m| match m {
                Value::Null => true,
                Value::Object(o) => o.is_empty(),
                _ => false,
            }),
        ) else {
            return Ok(None);
        };
        let matching: Vec<i32> = sqlx::query_scalar(
            "select quantity from cart_line_item where cart_id = $1 and variant_id = $2 \
             and deleted_at is null and not is_custom_price \
             and (metadata is null or metadata = '{}'::jsonb or metadata = 'null'::jsonb)",
        )
        .bind(id)
        .bind(variant_id)
        .fetch_all(db)
        .await?;
        let total = match matching.as_slice() {
            [] => quantity,
            [one] => quantity + i64::from(*one),
            _ => return Ok(None),
        };
        item_refusal(db, variant_id, &cart.currency, channel, total).await
    };
    locked!(state, id, crate::locking::CART, work)
}

/// `POST /store/carts/:id/line-items/:line_id` (`updateLineItemInCartWorkflow`): the cart, then
/// the item among its live items (`findLineItemToUpdateStep`): their 404s.
async fn update_item(
    state: &Shared,
    id: &str,
    line: &str,
    body: &Option<Value>,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    if let Err(answer) = validated(body, UPDATE_ITEM, query) {
        return Ok(answer);
    }
    let db = &state.db;
    let work = async {
        if cart(db, id).await?.is_none() {
            return Ok(Some(cart_not_found(id)));
        }
        if !line_in_cart(db, id, line).await? {
            return Ok(Some(not_found(&format!(
                "Line item with id: {line} was not found"
            ))));
        }
        // `validateCartStep` runs beside the update's own steps, which write the item before
        // the error compensates them (its `updated_at` moves: recorded). A completed cart goes to
        // Medusa.
        Ok(None)
    };
    locked!(state, id, crate::locking::CART, work)
}

async fn line_in_cart(db: &PgPool, cart: &str, line: &str) -> Result<bool, sqlx::Error> {
    let found: Option<i32> = sqlx::query_scalar(
        "select 1 from cart_line_item where id = $1 and cart_id = $2 and deleted_at is null",
    )
    .bind(line)
    .bind(cart)
    .fetch_optional(db)
    .await?;
    Ok(found.is_some())
}

/// `DELETE /store/carts/:id/line-items/:line_id` (`deleteLineItemsWorkflow`):
/// `validateLineItemsInCartStep` lists the live items of that id in that cart; the cart itself
/// is not read (a missing cart is the item's 404, a completed cart is not refused).
async fn delete_item(
    state: &Shared,
    id: &str,
    line: &str,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    if let Err(answer) = query_check(query) {
        return Ok(answer);
    }
    let db = &state.db;
    let work = async {
        Ok((!line_in_cart(db, id, line).await?)
            .then(|| not_found(&format!("Line item with id: {line} was not found"))))
    };
    locked!(state, id, crate::locking::CART, work)
}

/// `POST /store/carts/:id` (`updateCartWorkflow`): the cart, `validateCartStep` (beside the
/// sales channel and customer steps), then `prepareCartToUpdateStep` (a shipping country outside the
/// region) and `updateCartsStep` (an address id that does not exist; a `null` directly in an
/// array, a `TypeError` while it walks the update: 500). Those last ones only for a body of
/// addresses and metadata, on a cart whose sales channel is live and enabled and whose customer,
/// if any, exists, so no step fails before them.
async fn update(
    state: &Shared,
    id: &str,
    body: &Option<Value>,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    let change = match validated(body, UPDATE_CART, query) {
        Ok(change) => change.into_owned(),
        Err(answer) => return Ok(answer),
    };
    let db = &state.db;
    let work = async {
        let Some(cart) = cart(db, id).await? else {
            return Ok(Some(cart_not_found(id)));
        };
        // `validateCartStep` runs beside the sales channel and customer steps (none depends on
        // another): a completed cart whose customer is gone answers the customer's 404 instead
        // (recorded). Answered only when those steps pass: a live, enabled channel and a live
        // customer or none.
        let Some(channel) = cart.channel.as_deref() else {
            return Ok(None);
        };
        if !channel_enabled(db, channel).await? {
            return Ok(None);
        }
        if let Some(customer) = cart.customer_id.as_deref()
            && !customer_exists(db, customer).await?
        {
            return Ok(None);
        }
        // A completed cart: `validateCartStep` runs beside `updateCartsStep`, which writes the
        // cart before the error compensates it (its `updated_at` moves: recorded). Left to
        // Medusa.
        if cart.completed {
            return Ok(None);
        }
        let plain_keys = change.keys().all(|k| {
            matches!(
                k.as_str(),
                "shipping_address" | "billing_address" | "metadata"
            )
        });
        let (true, Some(region_id)) = (plain_keys, cart.region_id.as_deref()) else {
            return Ok(None);
        };
        // `prepareCartToUpdateStep`: `region.countries.find(c => c.iso_2 === country_code)`.
        let shipping = change.get("shipping_address").and_then(Value::as_object);
        if let Some(country) = shipping
            .and_then(|s| s.get("country_code"))
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
        {
            let region = sqlx::query(
                "select r.name, exists(select 1 from region_country c where c.region_id = r.id \
                   and c.deleted_at is null and c.iso_2 = $2) as inside \
                 from region r where r.id = $1 and r.deleted_at is null",
            )
            .bind(region_id)
            .bind(country)
            .fetch_optional(db)
            .await?;
            let Some(region) = region else {
                return Ok(None);
            };
            if region.get::<bool, _>("inside") {
                return Ok(None);
            }
            return Ok(Some(invalid(&format!(
                "Country with code {country} is not within region {}",
                region.get::<String, _>("name")
            ))));
        }
        // `updateCartsStep`.
        let walks_null = change.values().any(null_in_array);
        let ids: Vec<&str> = ["shipping_address", "billing_address"]
            .iter()
            .filter_map(|k| change.get(*k)?.get("id")?.as_str())
            .collect();
        match (walks_null, ids.as_slice()) {
            (true, []) => Ok(Some(unknown_error())),
            (false, [address]) => {
                let found: Option<i32> = sqlx::query_scalar(
                    "select 1 from cart_address where id = $1 and deleted_at is null",
                )
                .bind(address)
                .fetch_optional(db)
                .await?;
                Ok(found
                    .is_none()
                    .then(|| not_found(&format!("Address with id \"{address}\" not found"))))
            }
            _ => Ok(None),
        }
    };
    locked!(state, id, crate::locking::CART, work)
}

/// Whether a `null` sits directly in an array anywhere in `v`.
fn null_in_array(v: &Value) -> bool {
    match v {
        Value::Array(a) => a.iter().any(|e| e.is_null() || null_in_array(e)),
        Value::Object(m) => m.values().any(null_in_array),
        _ => false,
    }
}

/// `POST /store/carts/:id/customer`: the strict `authenticate("customer", ["session",
/// "bearer"])` (no credentials, or a header whose token cannot be a JWT: 401), the strict empty
/// body, then `transferCartCustomerWorkflow`: the cart, then the token's customer.
async fn customer(
    state: &Shared,
    id: &str,
    headers: &HeaderMap,
    body: &Option<Value>,
    who: &Who,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    let customer_id = match who {
        Who::Customer(c) => c.clone(),
        Who::Anonymous => {
            // `actor` takes a malformed token as no token; the strict middleware answers 401.
            let _ = headers;
            return Ok(Some(medusa_http::json(
                StatusCode::UNAUTHORIZED,
                &json!({ "message": "Unauthorized" }),
            )));
        }
    };
    if let Err(answer) = validated(body, CUSTOMER, query) {
        return Ok(answer);
    }
    let db = &state.db;
    if cart(db, id).await?.is_none() {
        return Ok(Some(cart_not_found(id)));
    }
    Ok((!customer_exists(db, &customer_id).await?)
        .then(|| not_found(&format!("Customer id not found: {customer_id}"))))
}

/// `POST /store/carts/:id/taxes` (`updateTaxLinesWorkflow` forced): the cart,
/// `validateCartStep`, then `getItemTaxLinesStep`: no shipping country is
/// `country code is required to calculate taxes`.
async fn taxes(
    state: &Shared,
    id: &str,
    body: &Option<Value>,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    if let Err(answer) = validated(body, SELECT_PARAMS, query) {
        return Ok(answer);
    }
    let db = &state.db;
    let work = async {
        let Some(cart) = cart(db, id).await? else {
            return Ok(Some(cart_not_found(id)));
        };
        if cart.completed {
            return Ok(Some(completed(id)));
        }
        let no_country = cart.shipping_country.flatten().is_none_or(|c| c.is_empty());
        Ok(no_country.then(|| invalid("country code is required to calculate taxes")))
    };
    locked!(state, id, crate::locking::CART, work)
}

/// `StoreAddCartShippingMethods`, a union of an option and a list of them: a body object
/// without `option_id` (and no `data` of another type) is the recorded
/// `Expected type: 'array' for field 'option_id', got: 'undefined'`. The option id of a
/// valid body with exactly one option, or the answer.
fn shipping_body(body: &Option<Value>) -> Result<String, Option<Response>> {
    let one = match body {
        None => return Err(None),
        Some(Value::Object(m)) => m,
        Some(Value::Array(a)) => match a.as_slice() {
            [Value::Object(m)] => m,
            _ => return Err(None),
        },
        Some(_) => return Err(None),
    };
    let data_fine = one.get("data").is_none_or(Value::is_object);
    match one.get("option_id") {
        None if data_fine && matches!(body, Some(Value::Object(_))) => Err(Some(invalid(
            "Invalid request: Expected type: 'array' for field 'option_id', got: 'undefined'",
        ))),
        Some(Value::String(s)) if data_fine => Ok(s.clone()),
        _ => Err(None),
    }
}

/// `POST /store/carts/:id/shipping-methods` (`addShippingMethodToCartWorkflow`): the cart,
/// `validateCartStep`, then `validateCartShippingOptionsStep`: an option that does not exist is
/// never among the cart's (`Shipping Options are invalid for cart.`), once
/// `listShippingOptionsForCartWithPricingWorkflow` has what it needs (a region, a currency and
/// a live sales channel).
async fn shipping_methods(
    state: &Shared,
    id: &str,
    body: &Option<Value>,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    let option = match shipping_body(body) {
        Ok(option) => option,
        Err(answer) => return Ok(answer),
    };
    if let Err(answer) = query_check(query) {
        return Ok(answer);
    }
    let db = &state.db;
    let work = async {
        let Some(cart) = cart(db, id).await? else {
            return Ok(Some(cart_not_found(id)));
        };
        if cart.completed {
            return Ok(Some(completed(id)));
        }
        let (Some(_), Some(channel), false) =
            (cart.region_id, cart.channel, cart.currency.is_empty())
        else {
            return Ok(None);
        };
        let channel_live: Option<i32> =
            sqlx::query_scalar("select 1 from sales_channel where id = $1 and deleted_at is null")
                .bind(&channel)
                .fetch_optional(db)
                .await?;
        let option_exists: Option<i32> =
            sqlx::query_scalar("select 1 from shipping_option where id = $1")
                .bind(&option)
                .fetch_optional(db)
                .await?;
        Ok((channel_live.is_some() && option_exists.is_none())
            .then(|| invalid("Shipping Options are invalid for cart.")))
    };
    locked!(state, id, crate::locking::CART, work)
}

/// `POST` and `DELETE /store/carts/:id/promotions` (`updateCartPromotionsWorkflow`): a cart
/// that does not exist is `undefined` to `validateCartStep` (a `TypeError`: 500), a completed
/// one its 400, then `getPromotionCodesToApply` on an add: the first code no live promotion has
/// (codes compared exactly).
async fn promotions(
    state: &Shared,
    id: &str,
    method: &Method,
    body: &Option<Value>,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    if *method != Method::POST && *method != Method::DELETE {
        return Ok(None);
    }
    let codes: Vec<String> = match validated(body, PROMO_CODES, query) {
        Ok(b) => b
            .get("promo_codes")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|c| c.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        Err(answer) => return Ok(answer),
    };
    let db = &state.db;
    let add = *method == Method::POST;
    let work = async {
        let Some(cart) = cart(db, id).await? else {
            return Ok(Some(unknown_error()));
        };
        if cart.completed {
            return Ok(Some(completed(id)));
        }
        if !add || codes.is_empty() {
            return Ok(None);
        }
        let known: Vec<String> = sqlx::query_scalar(
            "select code from promotion where code = any($1) and deleted_at is null",
        )
        .bind(&codes)
        .fetch_all(db)
        .await?;
        Ok(codes
            .iter()
            .find(|c| !known.contains(c))
            .map(|c| invalid(&format!("The promotion code {c} is invalid"))))
    };
    locked!(state, id, crate::locking::CART, work)
}

/// `POST /store/carts/:id/complete`: `completeCartWorkflow` runs with `throwOnError: false`;
/// on an error the route reads the cart first (a missing cart: `refetchCart`'s 404) and then
/// throws the workflow's: `validateCartItemsStep`, then `validateCartPaymentsStep` (a cart
/// that has to be paid needs a payment collection and a session in a processable status).
async fn complete(
    state: &Shared,
    id: &str,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    if let Err(answer) = query_check(query) {
        return Ok(answer);
    }
    let db = &state.db;
    let work = async {
        let Some(cart) = cart(db, id).await? else {
            return Ok(Some(not_found(&format!("Cart with id '{id}' not found"))));
        };
        let items: i64 = sqlx::query_scalar(
            "select count(*) from cart_line_item where cart_id = $1 and deleted_at is null",
        )
        .bind(id)
        .fetch_one(db)
        .await?;
        if items == 0 {
            return Ok(Some(invalid("Cannot complete a cart with no items")));
        }
        let Some(input) = super::carts::totals_input(db, id, &cart.currency).await? else {
            return Ok(None);
        };
        let Some(totals) = crate::totals::cart_totals(&input) else {
            return Ok(None);
        };
        let get = |name: &str| totals.cart.iter().find(|(n, _)| *n == name).map(|(_, v)| v);
        let (Some(total), Some(credit)) = (get("total"), get("credit_line_total")) else {
            return Ok(None);
        };
        // `canSkipPayment`: `credit_line_total >= 0 && total <= 0`.
        if Dec::zero().le(credit) && total.le(&Dec::zero()) {
            return Ok(None);
        }
        let collection: Option<String> = sqlx::query_scalar(
            "select p.id from cart_payment_collection l \
             join payment_collection p on p.id = l.payment_collection_id and p.deleted_at is null \
             where l.cart_id = $1 and l.deleted_at is null",
        )
        .bind(id)
        .fetch_optional(db)
        .await?;
        let Some(collection) = collection else {
            return Ok(Some(invalid(
                "Payment collection has not been initiated for cart",
            )));
        };
        let processable: i64 = sqlx::query_scalar(
            "select count(*) from payment_session where payment_collection_id = $1 \
             and deleted_at is null and status in \
             ('pending', 'requires_more', 'authorized', 'captured', 'pending_authorization')",
        )
        .bind(&collection)
        .fetch_one(db)
        .await?;
        Ok((processable == 0).then(|| invalid("Payment sessions are required to complete cart")))
    };
    locked!(state, id, crate::locking::COMPLETE_CART, work)
}

/// `POST /store/payment-collections`: the route answers the cart's collection when it has one;
/// otherwise `createPaymentCollectionForCartWorkflow` reads the cart (404 when missing).
async fn create_collection(
    state: &Shared,
    body: &Option<Value>,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    let cart_id = match validated(body, CREATE_COLLECTION, query) {
        Ok(b) => b
            .get("cart_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Err(answer) => return Ok(answer),
    };
    if !is_id(&cart_id) {
        return Ok(None);
    }
    let db = &state.db;
    let work = async {
        let linked: Option<i32> = sqlx::query_scalar(
            "select 1 from cart_payment_collection where cart_id = $1 and deleted_at is null",
        )
        .bind(&cart_id)
        .fetch_optional(db)
        .await?;
        if linked.is_some() || cart(db, &cart_id).await?.is_some() {
            return Ok(None);
        }
        Ok(Some(cart_not_found(&cart_id)))
    };
    locked!(state, &cart_id, crate::locking::CART, work)
}

/// `POST /store/payment-collections/:id/payment-sessions` (`createPaymentSessionsWorkflow`):
/// the collection (not required to exist: a missing one reaches a `TypeError` before anything
/// is written for an anonymous request, a 500), `validatePaymentProviderInRegionStep` (passed
/// here only when it returns early: no live cart with a region, or a completed one), then
/// `validatePaymentSessionsDeletableStep`, which refuses the first session that has a payment
/// to keep: answered only when exactly one session would.
async fn create_session(
    state: &Shared,
    collection: &str,
    body: &Option<Value>,
    who: &Who,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    if let Err(answer) = validated(body, CREATE_SESSION, query) {
        return Ok(answer);
    }
    let db = &state.db;
    let exists: Option<i32> =
        sqlx::query_scalar("select 1 from payment_collection where id = $1 and deleted_at is null")
            .bind(collection)
            .fetch_optional(db)
            .await?;
    if exists.is_none() {
        return Ok(matches!(who, Who::Anonymous).then(unknown_error));
    }
    let open_cart: Option<i32> = sqlx::query_scalar(
        "select 1 from cart_payment_collection l \
         join cart c on c.id = l.cart_id and c.deleted_at is null \
         where l.payment_collection_id = $1 and l.deleted_at is null \
           and c.region_id is not null and c.completed_at is null",
    )
    .bind(collection)
    .fetch_optional(db)
    .await?;
    if open_cart.is_some() {
        return Ok(None);
    }
    let sessions = sqlx::query(
        "select s.id, s.status, \
           case when s.status not in ('authorized', 'captured') then false \
                when p.id is null then true \
                when p.canceled_at is not null then false \
                when p.captured_at is null then true \
                else coalesce((select sum((r.raw_amount->>'value')::numeric) from refund r \
                       where r.payment_id = p.id and r.deleted_at is null), 0) \
                     < coalesce((p.raw_amount->>'value')::numeric, p.amount) end as kept \
         from payment_session s \
         left join payment p on p.payment_session_id = s.id and p.deleted_at is null \
         where s.payment_collection_id = $1 and s.deleted_at is null",
    )
    .bind(collection)
    .fetch_all(db)
    .await?;
    let refused: Vec<_> = sessions
        .iter()
        .filter(|s| {
            s.get::<String, _>("status") == "pending_authorization" || s.get::<bool, _>("kept")
        })
        .collect();
    let [session] = refused.as_slice() else {
        return Ok(None);
    };
    let (sid, status) = (
        session.get::<String, _>("id"),
        session.get::<String, _>("status"),
    );
    Ok(Some(not_allowed(&if status == "pending_authorization" {
        format!("Payment session with id: {sid} can't be replaced because its status is {status}")
    } else {
        format!(
            "Payment session with id: {sid} can't be replaced because it has an authorized or \
             captured payment"
        )
    })))
}

/// `POST /store/payment-collections/:id/payment-sessions/:session_id`: the body's 400s
/// (`payment_session_update.rs` answers the rest).
fn update_session(
    body: &Option<Value>,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    Ok(validated(body, UPDATE_SESSION, query).err().flatten())
}

/// `POST /store/carts` (`createCartWorkflow`), for a body of a region and items: the sales
/// channel of the key, the region and the customer steps (a token's customer that does not
/// exist: `retrieveCustomer`'s 404), then the variants, prices and stock of the items.
async fn create(
    state: &Shared,
    headers: &HeaderMap,
    body: &Option<Value>,
    who: &Who,
    query: Option<&str>,
) -> Result<Option<Response>, sqlx::Error> {
    let body = match validated(body, CREATE_CART, query) {
        Ok(b) => b.into_owned(),
        Err(answer) => return Ok(answer),
    };
    if body.keys().any(|k| k != "region_id" && k != "items") {
        return Ok(None);
    }
    let Some(region_id) = body.get("region_id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let db = &state.db;
    let region: Option<String> =
        sqlx::query_scalar("select currency_code from region where id = $1 and deleted_at is null")
            .bind(region_id)
            .fetch_optional(db)
            .await?;
    let Some(currency) = region else {
        return Ok(None);
    };
    let Some(channel) = key_channel(db, headers).await? else {
        return Ok(None);
    };
    if let Who::Customer(customer) = who
        && !customer_exists(db, customer).await?
    {
        return Ok(Some(not_found(&format!(
            "Customer with id: {customer} was not found"
        ))));
    }
    let items: Vec<&Map<String, Value>> = match body.get("items") {
        None => return Ok(None),
        Some(v) => v
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_object).collect())
            .unwrap_or_default(),
    };
    if items.is_empty()
        || items
            .iter()
            .any(|i| i.get("metadata").is_some_and(|m| !m.is_null()))
    {
        return Ok(None);
    }
    // `getVariantsAndItemsWithPrices`: every item's variant, in the body's order.
    let mut missing = Vec::new();
    for item in &items {
        let vid = item
            .get("variant_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match variant(db, vid).await? {
            Some(Variant::Missing | Variant::Unpublished) => missing.push(vid),
            Some(Variant::Published { .. }) => {}
            None => return Ok(None),
        }
    }
    if !missing.is_empty() {
        return Ok(Some(not_published(&missing)));
    }
    // `confirmVariantInventoryWorkflow`, each item for its own quantity.
    for item in &items {
        let vid = item
            .get("variant_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(quantity) = whole(item.get("quantity")) else {
            return Ok(None);
        };
        if let Some(answer) = item_refusal(db, vid, &currency, &channel, quantity).await? {
            // Another item before it could fail in a way this port does not decide.
            return Ok((items.len() == 1).then_some(answer));
        }
    }
    Ok(None)
}

/// The one live, enabled sales channel of the request's publishable key
/// (`ensurePublishableKeyAndSalesChannelMatch`, `findSalesChannelStep`). `None` for a key with
/// several channels, or a channel that is gone or disabled (other errors).
async fn key_channel(db: &PgPool, headers: &HeaderMap) -> Result<Option<String>, sqlx::Error> {
    let token = headers
        .get("x-publishable-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let channels: Vec<(Option<String>, Option<bool>)> = sqlx::query_as(
        "select s.id, not s.is_disabled from api_key a \
         join publishable_api_key_sales_channel l \
           on l.publishable_key_id = a.id and l.deleted_at is null \
         left join sales_channel s on s.id = l.sales_channel_id and s.deleted_at is null \
         where a.token = $1 and a.type = 'publishable' and a.deleted_at is null",
    )
    .bind(token)
    .fetch_all(db)
    .await?;
    Ok(match channels.as_slice() {
        [(Some(id), Some(true))] => Some(id.clone()),
        _ => None,
    })
}
