//! The payment step of the checkout, as Medusa 2.23 runs it with its one generic payment
//! provider, `pp_system_default` (`@medusajs/payment`'s `SystemPaymentProvider`). See
//! `rust/research/payments.md` for the workflows and what is left to Medusa.
//!
//! - `POST /store/payment-collections` (`{ cart_id }`): when the cart already has a payment
//!   collection, Medusa's route answers it and writes nothing; otherwise it runs
//!   `createPaymentCollectionForCartWorkflow`, which comes down to a `payment_collection` row
//!   (the cart's currency, its total as the amount, `not_paid`), the `cart_payment_collection`
//!   link and two module events (`payment.payment-collection.created`,
//!   `LinkCartPaymentCollection.attached`). Answered here for an open cart whose total is plain:
//!   no tax lines, adjustments or credit lines (the totals with those were not compared for this
//!   route), and an amount a JavaScript number holds exactly.
//! - `POST /store/payment-collections/:id/payment-sessions` (`{ provider_id }`, optionally
//!   `data`): `createPaymentSessionsWorkflow` for an anonymous shopper and the system provider,
//!   which comes down to deleting the collection's previous session (a hard delete) and inserting
//!   the new one (`pending`, the collection's amount and currency, `data` as sent or `{}`,
//!   `context` and `metadata` `{}`), with `payment.payment-session.deleted` and
//!   `payment.payment-session.created`. Answered here when the collection is `not_paid`, linked
//!   to one open cart whose region has the provider, and has at most one previous session, of
//!   the same provider, not authorized and without a payment.
//!
//! Both answer `{ payment_collection }` with the request's `fields`, read by the generic reader
//! from the payment module. Each write is one transaction that locks the cart or collection row;
//! a logged-in customer (Medusa then creates an account holder), any other provider, and
//! everything not listed goes to Medusa.

use super::{answerable, cart_update, carts, is_id, js_number, new_id, plain_query};
use super::{reply, take_fields};
use crate::{Shared, events::Event, fields::Node, graph::Graph, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

pub const CONFIG: &str = "store/payment-collections#retrievePaymentCollectionTransformQueryConfig";

/// The one provider ported: Medusa's own, which keeps no state outside Postgres.
pub(super) const SYSTEM_PROVIDER: &str = "pp_system_default";

/// Session statuses `validatePaymentSessionsDeletableStep` lets through without looking at a
/// payment (anything but `pending_authorization`, `authorized` and `captured`).
pub(crate) const DELETABLE: [&str; 4] = ["pending", "requires_more", "error", "canceled"];

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return unreadable();
    };
    let work = create_collection(&state, &parts.headers, parts.uri.query(), &bytes);
    let answer =
        crate::locking::hold_body_cart(&state.locking, &bytes, crate::locking::CART, work).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    super::cart_depth::or_refuse(
        &state,
        super::cart_depth::Route::CreateCollection,
        req,
        "create payment collection",
        answer,
    )
    .await
}

pub async fn create_session(
    State(state): State<Shared>,
    Path(collection_id): Path<String>,
    req: Request<Body>,
) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return unreadable();
    };
    let answer = new_session(
        &state,
        &collection_id,
        &parts.headers,
        parts.uri.query(),
        &bytes,
    )
    .await;
    let req = Request::from_parts(parts, Body::from(bytes));
    super::cart_depth::or_refuse(
        &state,
        super::cart_depth::Route::CreateSession,
        req,
        "create payment session",
        answer,
    )
    .await
}

fn unreadable() -> Response {
    medusa_http::json(
        StatusCode::BAD_REQUEST,
        &json!({ "type": "invalid_data", "message": "request body could not be read" }),
    )
}

/// What the routes need of the request: no customer (anonymous), or with `customer_ok` (a route
/// that never reads the actor) a customer's token too ([`super::cart_actor::anonymous_or_customer`]),
/// a JSON body, a query of only `fields`, and the bus to publish on. The field tree of the answer,
/// or `None`.
pub(super) fn plain_request(
    state: &Shared,
    headers: &HeaderMap,
    query: Option<&str>,
    customer_ok: bool,
) -> Option<Node> {
    let anonymous = if customer_ok {
        super::cart_actor::anonymous_or_customer(headers)
    } else {
        !headers.contains_key(header::AUTHORIZATION) && !headers.contains_key(header::COOKIE)
    };
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let node = plain_query(query).and_then(|mut q| {
        let node = take_fields(&mut q, CONFIG);
        q.is_empty().then_some(node)
    })?;
    (anonymous && is_json && state.events.is_some()).then_some(node)
}

/// The payment collection as Medusa's routes answer it (`{ payment_collection }`), or `None`
/// when the reader declines.
pub(super) async fn collection(
    db: &PgPool,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(mut found) = Graph::new(db, "payment")
        .fetch("PaymentCollection", &[id.to_owned()], node)
        .await?
    else {
        return Ok(None);
    };
    Ok(found
        .pop()
        .and_then(|c| reply(StatusCode::OK, json!({ "payment_collection": c }))))
}

/// A module's own event, as Medusa's bus stages it: internal, with `source`, `object` and
/// `action` in its metadata.
pub(crate) fn module_event(
    name: &'static str,
    id: &str,
    (source, object, action): (&str, &str, &str),
    group: &str,
) -> Event {
    let metadata: Map<String, Value> = [
        ("source", source),
        ("object", object),
        ("action", action),
        ("eventGroupId", group),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.into()))
    .collect();
    Event {
        name,
        data: json!({ "id": id }),
        metadata,
        internal: true,
    }
}

pub(super) async fn publish(state: &Shared, events: Vec<Event>, what: &str) {
    let Some(bus) = state.events.as_ref() else {
        return;
    };
    if let Err(err) = bus.emit(events).await {
        eprintln!("rustdusa: {what}, but its events were not published: {err}");
    }
}

/// Now, as Medusa writes it: JavaScript dates hold milliseconds.
pub(super) fn now() -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000))
}

/// An amount as Medusa stores it from a JavaScript number: the decimal text, when the number
/// prints back the same (`22.75`), so the `numeric` column and the raw value agree.
pub(crate) fn exact_amount(raw: &str) -> Option<String> {
    (prints_as(raw, raw) && !raw.starts_with('-')).then(|| raw.to_owned())
}

/// Whether the Postgres number `text` goes through a JavaScript number and prints as `expected`.
pub(crate) fn prints_as(text: &str, expected: &str) -> bool {
    let printed = js_number(text).map(|n| n.to_string());
    printed.as_deref() == Some(expected)
}

async fn create_collection(
    state: &Shared,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let cart_id = serde_json::from_slice::<Value>(body).ok().and_then(|v| {
        let body = v.as_object()?;
        let cart = body.get("cart_id")?.as_str()?;
        (body.len() == 1 && is_id(cart)).then(|| cart.to_owned())
    });
    let (Some(cart_id), Some(node)) = (cart_id, plain_request(state, headers, query, true)) else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }
    let db = &state.db;

    // The route answers a collection already linked to the cart, whatever the cart's state,
    // and writes nothing.
    let mut tx = db.begin().await?;
    let cart = sqlx::query(
        "select currency_code, completed_at is not null as completed from cart \
         where id = $1 and deleted_at is null for update",
    )
    .bind(&cart_id)
    .fetch_optional(&mut *tx)
    .await?;
    let links = sqlx::query(
        "select l.payment_collection_id as id, p.id is not null as live \
         from cart_payment_collection l \
         left join payment_collection p on p.id = l.payment_collection_id and p.deleted_at is null \
         where l.cart_id = $1 and l.deleted_at is null",
    )
    .bind(&cart_id)
    .fetch_all(&mut *tx)
    .await?;
    match links.as_slice() {
        [] => {}
        [link] if link.get::<bool, _>("live") => {
            tx.rollback().await?;
            let id: String = link.get("id");
            return collection(db, &id, &node).await;
        }
        _ => return Ok(None),
    }

    // `createPaymentCollectionForCartWorkflow`: an open cart, its total as the amount.
    let Some(cart) = cart.filter(|c| !c.get::<bool, _>("completed")) else {
        return Ok(None);
    };
    let currency: String = cart.get("currency_code");
    let Some(input) = carts::totals_input(db, &cart_id, &currency).await? else {
        return Ok(None);
    };
    let plain = |lines: &[crate::totals::Line]| {
        lines
            .iter()
            .all(|l| l.rates.is_empty() && l.adjustments.is_empty())
    };
    if !plain(&input.items) || !plain(&input.shipping_methods) || !input.credit_lines.is_empty() {
        return Ok(None);
    }
    let amount = crate::totals::cart_totals(&input)
        .and_then(|t| t.cart.into_iter().find(|(n, _)| *n == "total"))
        .and_then(|(_, total)| total.to_raw())
        .and_then(|raw| exact_amount(&raw));
    let Some(amount) = amount else {
        return Ok(None);
    };

    let id = new_id("pay_col");
    let link_id = new_id("capaycol");
    let now = now();
    sqlx::query(
        "insert into payment_collection \
           (id, currency_code, amount, raw_amount, status, created_at, updated_at) \
         values ($1, $2, $3::numeric, $4, 'not_paid', $5, $5)",
    )
    .bind(&id)
    .bind(currency.to_lowercase())
    .bind(&amount)
    .bind(json!({ "value": amount, "precision": 20 }))
    .bind(now)
    .execute(&mut *tx)
    .await?;
    // The link module leaves its dates to the table's defaults.
    sqlx::query(
        "insert into cart_payment_collection (id, cart_id, payment_collection_id) \
         values ($1, $2, $3)",
    )
    .bind(&link_id)
    .bind(&cart_id)
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let group = ulid::Ulid::new().to_string();
    publish(
        state,
        vec![
            module_event(
                "payment.payment-collection.created",
                &id,
                ("payment", "payment_collection", "created"),
                &group,
            ),
            module_event(
                "LinkCartPaymentCollection.attached",
                &link_id,
                (
                    "CartCartPaymentPaymentCollectionLink",
                    "LinkCartPaymentCollection",
                    "attached",
                ),
                &group,
            ),
        ],
        &format!("payment collection {id} created"),
    )
    .await;

    // The write is done; Medusa's own route now answers the linked collection without writing,
    // so a read declined here can be forwarded as it came.
    collection(db, &id, &node).await
}

async fn new_session(
    state: &Shared,
    collection_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let data = serde_json::from_slice::<Value>(body).ok().and_then(|v| {
        let body = v.as_object()?;
        if body.get("provider_id")?.as_str()? != SYSTEM_PROVIDER
            || body.keys().any(|k| k != "provider_id" && k != "data")
        {
            return None;
        }
        match body.get("data") {
            None => Some(Value::Object(Map::new())),
            Some(Value::Object(m)) if cart_update::plain_object(m) => {
                Some(Value::Object(m.clone()))
            }
            Some(_) => None,
        }
    });
    let (Some(data), Some(node), true) = (
        data,
        plain_request(state, headers, query, false),
        is_id(collection_id),
    ) else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }
    let db = &state.db;

    let mut tx = db.begin().await?;
    let found = sqlx::query(
        "select currency_code, amount::text as amount, raw_amount->>'value' as raw, \
           status = 'not_paid' as open \
         from payment_collection where id = $1 and deleted_at is null for update",
    )
    .bind(collection_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(found) = found.filter(|c| c.get::<bool, _>("open")) else {
        return Ok(None);
    };
    // The amount goes through a JavaScript number on the way to the session.
    let amount = match (
        found.get::<Option<String>, _>("amount"),
        found.get::<Option<String>, _>("raw"),
    ) {
        (Some(amount), Some(raw)) if prints_as(&amount, &raw) => exact_amount(&raw),
        _ => None,
    };
    let Some(amount) = amount else {
        return Ok(None);
    };
    let currency = found.get::<String, _>("currency_code").to_lowercase();

    // `validatePaymentProviderInRegionStep`: the collection's cart, open, in a region that has
    // the provider. A collection with no cart (an order's) is left to Medusa.
    let carts = sqlx::query(
        "select c.id, c.region_id is not null and c.completed_at is null \
           and exists(select 1 from region_payment_provider r \
                      join payment_provider p on p.id = r.payment_provider_id \
                        and p.deleted_at is null and p.is_enabled \
                      where r.region_id = c.region_id and r.payment_provider_id = $2 \
                        and r.deleted_at is null) as open \
         from cart_payment_collection l join cart c on c.id = l.cart_id and c.deleted_at is null \
         where l.payment_collection_id = $1 and l.deleted_at is null",
    )
    .bind(collection_id)
    .bind(SYSTEM_PROVIDER)
    .fetch_all(&mut *tx)
    .await?;
    let [cart] = carts.as_slice() else {
        return Ok(None);
    };
    if !cart.get::<bool, _>("open") {
        return Ok(None);
    }
    let cart_id: String = cart.get("id");

    // `validatePaymentSessionsDeletableStep` and `deletePaymentSessionsWorkflow`: the previous
    // session, of the same provider, replaceable without a payment.
    let previous = sqlx::query(
        "select s.id, s.provider_id = $2 and s.status = any($3) \
           and not exists(select 1 from payment p where p.payment_session_id = s.id) as deletable \
         from payment_session s where s.payment_collection_id = $1 and s.deleted_at is null",
    )
    .bind(collection_id)
    .bind(SYSTEM_PROVIDER)
    .bind(&DELETABLE[..])
    .fetch_all(&mut *tx)
    .await?;
    let previous = match previous.as_slice() {
        [] => None,
        [s] if s.get::<bool, _>("deletable") => Some(s.get::<String, _>("id")),
        _ => return Ok(None),
    };
    if let Some(old) = &previous {
        sqlx::query("delete from payment_session where id = $1")
            .bind(old)
            .execute(&mut *tx)
            .await?;
    }

    // `createPaymentSession`: the row, then the provider's answer (`{ data: {} }`, no status)
    // merged into it, in one flush.
    let id = new_id("payses");
    sqlx::query(
        "insert into payment_session (id, currency_code, amount, raw_amount, provider_id, data, \
           context, status, payment_collection_id, metadata, created_at, updated_at) \
         values ($1, $2, $3::numeric, $4, $5, $6, '{}'::jsonb, 'pending', $7, '{}'::jsonb, $8, $8)",
    )
    .bind(&id)
    .bind(&currency)
    .bind(&amount)
    .bind(json!({ "value": amount, "precision": 20 }))
    .bind(SYSTEM_PROVIDER)
    .bind(&data)
    .bind(collection_id)
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let group = ulid::Ulid::new().to_string();
    let mut events = Vec::new();
    if let Some(old) = &previous {
        events.push(module_event(
            "payment.payment-session.deleted",
            old,
            ("payment", "payment_session", "deleted"),
            &group,
        ));
    }
    events.push(module_event(
        "payment.payment-session.created",
        &id,
        ("payment", "payment_session", "created"),
        &group,
    ));
    publish(state, events, &format!("payment session {id} created")).await;

    if let Some(response) = collection(db, collection_id, &node).await? {
        return Ok(Some(response));
    }
    // The write is done: a read declined here is asked of Medusa through the route that answers
    // a cart's collection without writing.
    Ok(Some(medusa_read(state, &cart_id, headers, query).await))
}

/// `POST /store/payment-collections` for a cart that has its collection: Medusa answers it with
/// the request's `fields` and writes nothing.
async fn medusa_read(
    state: &Shared,
    cart_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Response {
    let uri = match query {
        Some(q) => format!("/store/payment-collections?{q}"),
        None => "/store/payment-collections".to_owned(),
    };
    let mut read = Request::new(Body::from(json!({ "cart_id": cart_id }).to_string()));
    *read.method_mut() = axum::http::Method::POST;
    *read.uri_mut() = uri.parse().expect("the request's own query");
    read.headers_mut().insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    if let Some(key) = headers.get("x-publishable-api-key") {
        read.headers_mut()
            .insert("x-publishable-api-key", key.clone());
    }
    state.upstream.forward(read).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_a_number_holds() {
        assert_eq!(exact_amount("30").as_deref(), Some("30"));
        assert_eq!(exact_amount("22.75").as_deref(), Some("22.75"));
        assert_eq!(exact_amount("0").as_deref(), Some("0"));
        assert!(exact_amount("0.33333333333333333333").is_none());
        assert!(exact_amount("-5").is_none());
    }
}
