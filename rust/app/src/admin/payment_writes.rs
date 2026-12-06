//! The Admin API's payment writes with Medusa's own provider, `pp_system_default`
//! (`@medusajs/medusa/dist/api/admin/payments` and `.../payment-collections`); see
//! `rust/research/payment-writes.md`.
//!
//! - `POST /admin/payments/:id/capture` (`capturePaymentWorkflow`): the payment module's
//!   `capturePayment` (a `capture` row, the payment's `captured_at` once it is fully captured,
//!   `maybeUpdatePaymentCollection_`), then, for a payment of an order, one `order_transaction`
//!   per new capture and the order summary's `paid_total`, `transaction_total` and
//!   `pending_difference` (`addOrderTransactions`), and `payment.captured`. Answered with the
//!   payment read again (`refetchPayment`, as `GET /admin/payments/:id`).
//! - `POST /admin/payment-collections` (`createOrderPaymentCollectionWorkflow`): a `not_paid`
//!   collection in the order's currency for the body's amount, linked to the order.
//! - `DELETE /admin/payment-collections/:id` (`deleteOrderPaymentCollections`): a `not_paid`
//!   collection's links removed with `remoteLink.delete`, which soft deletes the link rows, the
//!   collection and its sessions.
//! - `POST /admin/payment-collections/:id/payment-sessions` (`createPaymentSessionsWorkflow`
//!   with no customer): the previous session deleted, a new `pending` one.
//! - `POST /admin/payment-collections/:id/mark-as-paid` (`markPaymentCollectionAsPaid`): a
//!   session of the system provider, authorized (a `payment`), then captured in full.
//!
//! Answered for a plain bearer token of an admin user, a JSON body of exactly the validator's
//! keys, a query of only `fields`, the system provider, amounts with at most two decimals in a
//! currency of two, and the plain data shapes below; every error and anything else goes to Medusa
//! untouched. Each write is one database transaction (Medusa runs one per step); its events go
//! on Medusa's bus after the commit, the workflow's event first, as Medusa releases them.
//!
//! Left to Medusa: `POST /admin/payments/:id/refund` (the refund workflow adds a credit line
//! through a confirmed order change, which bumps the order's version: see `order_changes`),
//! `POST /admin/orders/:id/payment-sessions/authorize` (it requires a `pending_authorization`
//! session, which the system provider never leaves: every call is an error), and
//! `POST /admin/orders/:id/credit-lines` (a confirmed order change too).

use super::writes::{self, Link, Published};
use crate::{
    Shared,
    admin::payments::{PAYMENTS, keys_out_of_order},
    admin_customers,
    decimal::Dec,
    events::Event,
    fields::Node,
    graph::Graph,
    store::{
        self, cart_update, is_id, js_number, new_id, or_forward,
        payment_collections::{DELETABLE, exact_amount, prints_as},
    },
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

pub const COLLECTION_CONFIG: &str =
    "admin/payment-collections#retrievePaymentCollectionTransformQueryConfig";

const SYSTEM_PROVIDER: &str = "pp_system_default";

/// Currencies `Intl.NumberFormat` writes with two fraction digits: with amounts of at most two
/// decimals, the payment module's `roundToCurrencyPrecision` leaves them as they are.
const TWO_DIGITS: [&str; 19] = [
    "eur", "usd", "gbp", "cad", "aud", "nzd", "chf", "dkk", "nok", "sek", "pln", "czk", "mxn",
    "brl", "pen", "inr", "zar", "sgd", "hkd",
];

pub(crate) const ORDER_PAYMENT_COLLECTION: Link = Link {
    table: "order_payment_collection",
    prefix: "ordpay",
    source: "OrderOrderPaymentPaymentCollectionLink",
    object: "LinkOrderPaymentCollection",
    attached: "LinkOrderPaymentCollection.attached",
    detached: "LinkOrderPaymentCollection.detached",
};

type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;

/// An amount this port computes with: a plain decimal of at most two decimals.
fn amount(text: &str) -> Option<Dec> {
    let frac = text.split_once('.').map_or(0, |(_, f)| f.len());
    (frac <= 2).then(|| Dec::parse(text)).flatten()
}

/// A JSON number of a request body as JavaScript reads it, when positive and plain.
fn body_amount(v: &Value) -> Option<(Dec, String)> {
    let Value::Number(n) = v else {
        return None;
    };
    let text = js_number(&n.to_string())?.to_string();
    let d = amount(&text)?;
    (!text.starts_with('-') && !d.is_zero()).then_some((d, text))
}

fn raw(d: &Dec) -> Option<Value> {
    Some(json!({ "value": d.to_raw()?, "precision": 20 }))
}

/// A big number as its `numeric` column takes it: the raw text.
fn text(d: &Dec) -> Option<String> {
    d.to_raw()
}

fn currency_ok(code: &str) -> bool {
    TWO_DIGITS.contains(&code.to_lowercase().as_str())
}

/// The sum of raw amounts, each one a plain amount; `None` otherwise.
fn sum(values: &[String]) -> Option<Dec> {
    values
        .iter()
        .try_fold(Dec::zero(), |acc, v| Some(acc.add(&amount(v)?)))
}

/// `a >= b`.
fn ge(a: &Dec, b: &Dec) -> bool {
    b.le(a)
}

async fn read_body(req: Request<Body>) -> Option<(Parts, axum::body::Bytes)> {
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, 2 << 20).await.ok()?;
    Some((parts, bytes))
}

fn rebuild(parts: Parts, bytes: axum::body::Bytes) -> Request<Body> {
    Request::from_parts(parts, Body::from(bytes))
}

/// The answer of a write that read its row again: when the reader declines after the commit,
/// Medusa's own `GET` route with the same query answers it (it reads the same rows and writes
/// nothing).
async fn medusa_get(state: &Shared, parts: &Parts, path: String) -> Response {
    let query = parts
        .uri
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let mut req = Request::builder()
        .method(Method::GET)
        .uri(format!("{path}{query}"))
        .body(Body::empty())
        .expect("request");
    for (name, value) in &parts.headers {
        if name != header::CONTENT_TYPE && name != header::CONTENT_LENGTH {
            req.headers_mut().append(name, value.clone());
        }
    }
    state.upstream.forward(req).await
}

// ---------------------------------------------------------------------------------------------
// Shared steps

/// `maybeUpdatePaymentCollection_`: the collection's authorized (its `authorized` sessions),
/// captured and refunded amounts and its status, `completed_at` set when it is fully captured.
/// `None` when an amount is not a plain one.
async fn refresh_collection(
    tx: &mut Tx<'_>,
    id: &str,
    at: chrono::DateTime<chrono::Utc>,
    published: &mut Published,
) -> Result<Option<()>, sqlx::Error> {
    let row = sqlx::query(
        "select currency_code, raw_amount->>'value' as amount, \
           (select coalesce(array_agg(raw_amount->>'value'), '{}') from payment_session \
              where payment_collection_id = c.id and deleted_at is null \
                and status = 'authorized') as authorized, \
           (select count(*) from payment_session \
              where payment_collection_id = c.id and deleted_at is null) as sessions, \
           (select coalesce(array_agg(x.raw_amount->>'value'), '{}') from capture x \
              join payment p on p.id = x.payment_id and p.deleted_at is null \
              where p.payment_collection_id = c.id and x.deleted_at is null) as captured, \
           (select coalesce(array_agg(x.raw_amount->>'value'), '{}') from refund x \
              join payment p on p.id = x.payment_id and p.deleted_at is null \
              where p.payment_collection_id = c.id and x.deleted_at is null) as refunded \
         from payment_collection c where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let (Some(total), Some(authorized), Some(captured), Some(refunded)) = (
        row.get::<Option<String>, _>("amount")
            .as_deref()
            .and_then(amount),
        sum(&row.get::<Vec<Option<String>>, _>("authorized")
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .unwrap_or_else(|| vec!["x".into()])),
        sum(&row.get::<Vec<Option<String>>, _>("captured")
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .unwrap_or_else(|| vec!["x".into()])),
        sum(&row.get::<Vec<Option<String>>, _>("refunded")
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .unwrap_or_else(|| vec!["x".into()])),
    ) else {
        return Ok(None);
    };
    if !currency_ok(&row.get::<String, _>("currency_code")) {
        return Ok(None);
    }
    let sessions: i64 = row.get("sessions");
    let mut status = if sessions == 0 {
        "not_paid"
    } else {
        "awaiting"
    };
    if !authorized.le(&Dec::zero()) {
        status = if ge(&authorized, &total) {
            "authorized"
        } else {
            "partially_authorized"
        };
    }
    let completed = ge(&captured, &total);
    if completed {
        status = "completed";
    }
    let (Some(a), Some(c), Some(r), Some(ra), Some(rc), Some(rr)) = (
        text(&authorized),
        text(&captured),
        text(&refunded),
        raw(&authorized),
        raw(&captured),
        raw(&refunded),
    ) else {
        return Ok(None);
    };
    sqlx::query(
        "update payment_collection set status = $2, authorized_amount = $3::numeric, \
           raw_authorized_amount = $4, captured_amount = $5::numeric, raw_captured_amount = $6, \
           refunded_amount = $7::numeric, raw_refunded_amount = $8, \
           completed_at = case when $9 then $10 else completed_at end, updated_at = $10 \
         where id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(&a)
    .bind(&ra)
    .bind(&c)
    .bind(&rc)
    .bind(&r)
    .bind(&rr)
    .bind(completed)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    published.module(
        "payment.payment-collection.updated",
        ("payment", "payment_collection", "updated"),
        id,
    );
    Ok(Some(()))
}

/// `addOrderTransactions` for one transaction: the row (the order's version, the currency in
/// lower case) and the summary of that version: `paid_total` (or `refunded_total` for a
/// negative amount) and `transaction_total` move by the amount, `pending_difference` the other
/// way. `None` when the summary is not one plain row.
async fn add_transaction(
    tx: &mut Tx<'_>,
    order: (&str, i32),
    (value, currency, reference, reference_id): (&Dec, &str, &str, &str),
    at: chrono::DateTime<chrono::Utc>,
    published: &mut Published,
) -> Result<Option<()>, sqlx::Error> {
    let (order_id, version) = order;
    let summaries = sqlx::query(
        "select id, totals from order_summary \
         where order_id = $1 and version = $2 and deleted_at is null for update",
    )
    .bind(order_id)
    .bind(version)
    .fetch_all(&mut **tx)
    .await?;
    let [summary] = summaries.as_slice() else {
        return Ok(None);
    };
    let summary_id: String = summary.get("id");
    let Value::Object(mut totals) = summary.get::<Value, _>("totals") else {
        return Ok(None);
    };
    let read = |totals: &Map<String, Value>, key: &str| -> Option<Dec> {
        let n = totals.get(key)?.as_number()?;
        amount(&js_number(&n.to_string())?.to_string())
    };
    let positive = !value.le(&Dec::zero());
    let moved = if positive {
        "paid_total"
    } else {
        "refunded_total"
    };
    let (Some(moved_total), Some(transaction_total), Some(pending)) = (
        read(&totals, moved),
        read(&totals, "transaction_total"),
        read(&totals, "pending_difference"),
    ) else {
        return Ok(None);
    };
    let moved_total = if positive {
        moved_total.add(value)
    } else {
        moved_total.add(&value.abs())
    };
    let new_transaction_total = transaction_total.add(value);
    let new_pending = pending.sub(&new_transaction_total.sub(&transaction_total));
    for (key, d) in [
        (moved, &moved_total),
        ("transaction_total", &new_transaction_total),
        ("pending_difference", &new_pending),
    ] {
        let (Some(number), Some(raw_value)) = (d.to_raw().as_deref().and_then(js_number), raw(d))
        else {
            return Ok(None);
        };
        totals.insert(key.to_owned(), number);
        totals.insert(format!("raw_{key}"), raw_value);
    }
    let (Some(amount_text), Some(amount_raw)) = (text(value), raw(value)) else {
        return Ok(None);
    };
    let trx_id = new_id("ordtrx");
    sqlx::query(
        "insert into order_transaction (id, order_id, version, amount, raw_amount, currency_code, \
           reference, reference_id, created_at, updated_at) \
         values ($1, $2, $3, $4::numeric, $5, $6, $7, $8, $9, $9)",
    )
    .bind(&trx_id)
    .bind(order_id)
    .bind(version)
    .bind(&amount_text)
    .bind(&amount_raw)
    .bind(currency.to_lowercase())
    .bind(reference)
    .bind(reference_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    sqlx::query("update order_summary set totals = $2, updated_at = $3 where id = $1")
        .bind(&summary_id)
        .bind(Value::Object(totals))
        .bind(at)
        .execute(&mut **tx)
        .await?;
    published.module(
        "order.order-transaction.created",
        ("order", "order_transaction", "created"),
        &trx_id,
    );
    published.module(
        "order.order-summary.updated",
        ("order", "order_summary", "updated"),
        &summary_id,
    );
    Ok(Some(()))
}

/// `capturePaymentWorkflow`: the payment module's `capturePayment` with the system provider,
/// then the order's transactions. `None` (and the transaction is to be dropped) for anything
/// Medusa would refuse or this port has not been checked against.
async fn capture_payment(
    tx: &mut Tx<'_>,
    payment_id: &str,
    requested: Option<Dec>,
    actor: &str,
    at: chrono::DateTime<chrono::Utc>,
    published: &mut Published,
) -> Result<Option<()>, sqlx::Error> {
    let payment = sqlx::query(
        "select raw_amount->>'value' as amount, currency_code, data = '{}'::jsonb as plain, \
           captured_at is not null as captured, canceled_at is not null as canceled, \
           provider_id, payment_collection_id \
         from payment where id = $1 and deleted_at is null for update",
    )
    .bind(payment_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(payment) = payment else {
        return Ok(None);
    };
    let currency: String = payment.get("currency_code");
    let authorized = payment
        .get::<Option<String>, _>("amount")
        .as_deref()
        .and_then(amount);
    let (Some(authorized), true, false, true, true) = (
        authorized,
        payment.get::<bool, _>("plain"),
        payment.get::<bool, _>("canceled"),
        payment.get::<String, _>("provider_id") == SYSTEM_PROVIDER,
        currency_ok(&currency),
    ) else {
        return Ok(None);
    };
    let collection_id: String = payment.get("payment_collection_id");
    let captures = sqlx::query(
        "select id, raw_amount->>'value' as amount from capture \
         where payment_id = $1 and deleted_at is null order by created_at, id",
    )
    .bind(payment_id)
    .fetch_all(&mut **tx)
    .await?;
    let mut new_capture = None;
    if !payment.get::<bool, _>("captured") {
        // No amount: the payment's whole amount, whatever was captured already (Medusa's).
        let value = requested.unwrap_or_else(|| authorized.clone());
        let Some(captured) = sum(&captures
            .iter()
            .map(|c| c.get::<Option<String>, _>("amount").unwrap_or_default())
            .collect::<Vec<_>>())
        else {
            return Ok(None);
        };
        if !value.le(&authorized.sub(&captured)) {
            return Ok(None);
        }
        let fully = ge(&captured.add(&value), &authorized);
        let (Some(value_text), Some(value_raw)) = (text(&value), raw(&value)) else {
            return Ok(None);
        };
        let capture_id = new_id("capt");
        sqlx::query(
            "insert into capture (id, amount, raw_amount, payment_id, created_at, updated_at, \
               created_by) values ($1, $2::numeric, $3, $4, $5, $5, $6)",
        )
        .bind(&capture_id)
        .bind(&value_text)
        .bind(&value_raw)
        .bind(payment_id)
        .bind(at)
        .bind(actor)
        .execute(&mut **tx)
        .await?;
        published.module(
            "payment.capture.created",
            ("payment", "capture", "created"),
            &capture_id,
        );
        // The provider answers `{ data: {} }`: the payment changes only when it is now fully
        // captured (an update that changes nothing writes nothing).
        if fully {
            sqlx::query(
                "update payment set data = '{}'::jsonb, captured_at = $2, updated_at = $2 \
                 where id = $1",
            )
            .bind(payment_id)
            .bind(at)
            .execute(&mut **tx)
            .await?;
            published.module(
                "payment.payment.updated",
                ("payment", "payment", "updated"),
                payment_id,
            );
        }
        new_capture = Some((capture_id, value));
    }
    if refresh_collection(tx, &collection_id, at, published)
        .await?
        .is_none()
    {
        return Ok(None);
    }

    // The workflow: the collection's order, and a transaction for each capture it lacks.
    let orders = sqlx::query(
        "select o.id, o.version from order_payment_collection l \
         join \"order\" o on o.id = l.order_id and o.deleted_at is null \
         where l.payment_collection_id = $1 and l.deleted_at is null",
    )
    .bind(&collection_id)
    .fetch_all(&mut **tx)
    .await?;
    let (order_id, version): (String, i32) = match orders.as_slice() {
        [] => return Ok(Some(())),
        [o] => (o.get("id"), o.get("version")),
        _ => return Ok(None),
    };
    let missing: Vec<String> = sqlx::query_scalar(
        "select c.id from capture c where c.payment_id = $1 and c.deleted_at is null \
           and not exists (select 1 from order_transaction t where t.order_id = $2 \
             and t.reference = 'capture' and t.reference_id = c.id and t.deleted_at is null)",
    )
    .bind(payment_id)
    .bind(&order_id)
    .fetch_all(&mut **tx)
    .await?;
    // Only the new capture may lack one: an older capture would be written with this request's
    // amount (`input.amount ?? capture.raw_amount`), a case not checked.
    match (&new_capture, missing.as_slice()) {
        (None, []) => Ok(Some(())),
        (Some((capture_id, value)), [only]) if only == capture_id => {
            add_transaction(
                tx,
                (&order_id, version),
                (value, &currency, "capture", capture_id),
                at,
                published,
            )
            .await
        }
        _ => Ok(None),
    }
}

/// `createPaymentSessionsWorkflow` with no customer, for a collection with no cart: its previous
/// session (at most one, replaceable without a payment) hard deleted, then a `pending` one with
/// the collection's amount. The new session's id, or `None`.
async fn new_session(
    tx: &mut Tx<'_>,
    collection_id: &str,
    data: &Value,
    at: chrono::DateTime<chrono::Utc>,
    published: &mut Published,
) -> Result<Option<(String, String, String)>, sqlx::Error> {
    let found = sqlx::query(
        "select currency_code, amount::text as amount, raw_amount->>'value' as raw, \
           status = 'not_paid' as open, \
           exists(select 1 from cart_payment_collection l where l.payment_collection_id = c.id \
                    and l.deleted_at is null) as has_cart \
         from payment_collection c where id = $1 and deleted_at is null for update",
    )
    .bind(collection_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(found) = found.filter(|c| c.get::<bool, _>("open") && !c.get::<bool, _>("has_cart"))
    else {
        return Ok(None);
    };
    let session_amount = match (
        found.get::<Option<String>, _>("amount"),
        found.get::<Option<String>, _>("raw"),
    ) {
        (Some(a), Some(r)) if prints_as(&a, &r) => exact_amount(&r),
        _ => None,
    };
    let Some(session_amount) = session_amount.filter(|a| amount(a).is_some()) else {
        return Ok(None);
    };
    let currency = found.get::<String, _>("currency_code").to_lowercase();
    if !currency_ok(&currency) {
        return Ok(None);
    }
    let previous = sqlx::query(
        "select s.id, s.provider_id = $2 and s.status = any($3) \
           and not exists(select 1 from payment p where p.payment_session_id = s.id) as deletable \
         from payment_session s where s.payment_collection_id = $1 and s.deleted_at is null",
    )
    .bind(collection_id)
    .bind(SYSTEM_PROVIDER)
    .bind(&DELETABLE[..])
    .fetch_all(&mut **tx)
    .await?;
    match previous.as_slice() {
        [] => {}
        [s] if s.get::<bool, _>("deletable") => {
            let old: String = s.get("id");
            sqlx::query("delete from payment_session where id = $1")
                .bind(&old)
                .execute(&mut **tx)
                .await?;
            published.module(
                "payment.payment-session.deleted",
                ("payment", "payment_session", "deleted"),
                &old,
            );
        }
        _ => return Ok(None),
    }
    let id = new_id("payses");
    sqlx::query(
        "insert into payment_session (id, currency_code, amount, raw_amount, provider_id, data, \
           context, status, payment_collection_id, metadata, created_at, updated_at) \
         values ($1, $2, $3::numeric, $4, $5, $6, '{}'::jsonb, 'pending', $7, '{}'::jsonb, $8, $8)",
    )
    .bind(&id)
    .bind(&currency)
    .bind(&session_amount)
    .bind(json!({ "value": session_amount, "precision": 20 }))
    .bind(SYSTEM_PROVIDER)
    .bind(data)
    .bind(collection_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    published.module(
        "payment.payment-session.created",
        ("payment", "payment_session", "created"),
        &id,
    );
    Ok(Some((id, session_amount, currency)))
}

// ---------------------------------------------------------------------------------------------
// Routes

/// `POST /admin/payments/:id/capture` (`{ amount? }`).
pub async fn capture(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let answer = capture_answer(&state, &id, &parts, &bytes).await;
    match answer {
        Ok(Captured::Answer(res)) => res,
        Ok(Captured::Written) => medusa_get(&state, &parts, format!("/admin/payments/{id}")).await,
        Ok(Captured::Declined) => state.upstream.forward(rebuild(parts, bytes)).await,
        Err(err) => {
            eprintln!("rustdusa: capture payment {id}: {err}");
            state.upstream.forward(rebuild(parts, bytes)).await
        }
    }
}

enum Captured {
    Answer(Response),
    /// The write is done; the answer must be read elsewhere.
    Written,
    Declined,
}

async fn capture_answer(
    state: &Shared,
    id: &str,
    parts: &Parts,
    bytes: &[u8],
) -> Result<Captured, sqlx::Error> {
    if !is_id(id) || keys_out_of_order(parts.uri.query(), PAYMENTS.one_config) {
        return Ok(Captured::Declined);
    }
    let Some(node) = admin_customers::retrieve_node(parts.uri.query(), &PAYMENTS) else {
        return Ok(Captured::Declined);
    };
    let Some(pre) = writes::prelude(state, parts, PAYMENTS.one_config).await else {
        return Ok(Captured::Declined);
    };
    let Some(body) = writes::object_body(parts, bytes) else {
        return Ok(Captured::Declined);
    };
    let requested = match (body.len(), body.get("amount")) {
        (0, None) => None,
        (1, Some(v)) => match body_amount(v) {
            Some((d, _)) => Some(d),
            None => return Ok(Captured::Declined),
        },
        _ => return Ok(Captured::Declined),
    };
    let at = writes::now();
    let mut published = Published::new();
    let mut tx = state.db.begin().await?;
    if capture_payment(&mut tx, id, requested, &pre.actor, at, &mut published)
        .await?
        .is_none()
    {
        return Ok(Captured::Declined);
    }
    tx.commit().await?;
    published
        .events
        .insert(0, workflow_event(&published, "payment.captured", json!({ "id": id })));
    published
        .publish(pre.events, &format!("payment {id} captured"))
        .await;
    Ok(
        match admin_customers::retrieve_by_id(&state.db, &PAYMENTS, id, &node).await {
            Ok(Some(res)) => Captured::Answer(res),
            _ => Captured::Written,
        },
    )
}

/// A workflow's event in `published`'s group, with its own data.
pub(crate) fn workflow_event(published: &Published, name: &'static str, data: Value) -> Event {
    let group = published
        .events
        .first()
        .and_then(|e| e.metadata.get("eventGroupId").cloned())
        .unwrap_or_else(|| Value::String(ulid::Ulid::new().to_string()));
    Event {
        name,
        data,
        metadata: [("eventGroupId".to_owned(), group)].into_iter().collect(),
        internal: false,
    }
}

/// The payment collection answered with `node`, when the reader takes it.
///
/// A session's payment read in full (`*payment_sessions` holds it) carries `payment_session_id`
/// after `deleted_at` in Medusa's answer, the back reference the generic reader leaves out under
/// its session: seen on Medusa 2.23.1 (`mark-as-paid`), as for the order's payments in
/// [`crate::store::orders`].
async fn collection_answer(
    state: &Shared,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(mut found) = Graph::new(&state.db, "payment")
        .fetch("PaymentCollection", &[id.to_owned()], node)
        .await?
    else {
        return Ok(None);
    };
    let Some(mut collection) = found.pop() else {
        return Ok(None);
    };
    if let Some(Value::Array(sessions)) = collection.get_mut("payment_sessions") {
        for session in sessions {
            let session_id = session.get("id").cloned();
            if let (Some(session_id), Some(Value::Object(payment))) =
                (session_id, session.get_mut("payment"))
                && !payment.contains_key("payment_session_id")
                && payment.contains_key("deleted_at")
            {
                session_id_after_deleted_at(payment, session_id);
            }
        }
    }
    if let Some(Value::Array(payments)) = collection.get_mut("payments") {
        for payment in payments {
            if let Some(p) = payment.as_object_mut()
                && p.contains_key("deleted_at")
                && let Some(session_id) = p.shift_remove("payment_session_id")
            {
                session_id_after_deleted_at(p, session_id);
            }
        }
    }
    Ok(store::reply(
        axum::http::StatusCode::OK,
        json!({ "payment_collection": collection }),
    ))
}

/// `payment_session_id` placed right after `deleted_at`, for a payment read in full.
fn session_id_after_deleted_at(payment: &mut Map<String, Value>, session_id: Value) {
    let mut moved = Map::new();
    for (k, v) in std::mem::take(payment) {
        let after = k == "deleted_at";
        moved.insert(k, v);
        if after {
            moved.insert("payment_session_id".into(), session_id.clone());
        }
    }
    *payment = moved;
}

/// There is no `GET` for a payment collection: before writing, the reader must take `node` on
/// an existing collection (`probe`), so that the answer after the write is one it writes.
async fn readable(state: &Shared, probe: &str, node: &Node) -> Result<bool, sqlx::Error> {
    Ok(collection_answer(state, probe, node).await?.is_some())
}

/// `POST /admin/payment-collections` (`{ order_id, amount }`).
pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let answer = create_answer(&state, &parts, &bytes).await;
    or_forward(&state, rebuild(parts, bytes), "create payment collection", answer).await
}

async fn create_answer(
    state: &Shared,
    parts: &Parts,
    bytes: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(pre) = writes::prelude(state, parts, COLLECTION_CONFIG).await else {
        return Ok(None);
    };
    let Some(body) = writes::object_body(parts, bytes) else {
        return Ok(None);
    };
    let (Some(order_id), Some((value, _))) = (
        body.get("order_id").and_then(Value::as_str),
        body.get("amount").and_then(body_amount),
    ) else {
        return Ok(None);
    };
    if body.len() != 2 || !is_id(order_id) {
        return Ok(None);
    }
    let db = &state.db;
    let order = sqlx::query(
        "select o.currency_code, (select l.payment_collection_id from order_payment_collection l \
           join payment_collection c on c.id = l.payment_collection_id and c.deleted_at is null \
           where l.order_id = o.id and l.deleted_at is null order by l.id limit 1) as probe \
         from \"order\" o where o.id = $1 and o.deleted_at is null",
    )
    .bind(order_id)
    .fetch_optional(db)
    .await?;
    let Some(order) = order else {
        return Ok(None);
    };
    let currency = order.get::<String, _>("currency_code").to_lowercase();
    let Some(probe) = order.get::<Option<String>, _>("probe") else {
        return Ok(None);
    };
    if !currency_ok(&currency) || !readable(state, &probe, &pre.node).await? {
        return Ok(None);
    }
    let (Some(value_text), Some(value_raw)) = (text(&value), raw(&value)) else {
        return Ok(None);
    };
    let at = writes::now();
    let id = new_id("pay_col");
    let link = new_id(ORDER_PAYMENT_COLLECTION.prefix);
    let mut tx = db.begin().await?;
    sqlx::query(
        "insert into payment_collection (id, currency_code, amount, raw_amount, status, \
           created_at, updated_at) values ($1, $2, $3::numeric, $4, 'not_paid', $5, $5)",
    )
    .bind(&id)
    .bind(&currency)
    .bind(&value_text)
    .bind(&value_raw)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into order_payment_collection (id, order_id, payment_collection_id) \
         values ($1, $2, $3)",
    )
    .bind(&link)
    .bind(order_id)
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "payment.payment-collection.created",
        ("payment", "payment_collection", "created"),
        &id,
    );
    published.link(
        &ORDER_PAYMENT_COLLECTION,
        "attached",
        ORDER_PAYMENT_COLLECTION.attached,
        std::slice::from_ref(&link),
    );
    published
        .publish(pre.events, &format!("payment collection {id} created"))
        .await;
    Ok(Some(match collection_answer(state, &id, &pre.node).await? {
        Some(res) => res,
        None => writes::error(500, "unknown_error", "An unknown error occurred.".into()),
    }))
}

/// `DELETE /admin/payment-collections/:id`.
pub async fn delete(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let answer = delete_answer(&state, &id, &parts, &bytes).await;
    or_forward(&state, rebuild(parts, bytes), "delete payment collection", answer).await
}

async fn delete_answer(
    state: &Shared,
    id: &str,
    parts: &Parts,
    bytes: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(events) = writes::delete_prelude(state, parts, bytes).await else {
        return Ok(None);
    };
    if !is_id(id) {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    // A `not_paid` collection of one order and nothing else: no cart, no payment, no provider
    // restriction (`payment_collection_payment_providers`).
    let found = sqlx::query(
        "select status = 'not_paid' as open, \
           (select count(*) from order_payment_collection l where l.payment_collection_id = c.id \
              and l.deleted_at is null) as orders, \
           exists(select 1 from cart_payment_collection l where l.payment_collection_id = c.id \
              and l.deleted_at is null) \
           or exists(select 1 from payment p where p.payment_collection_id = c.id) \
           or exists(select 1 from payment_collection_payment_providers x \
              where x.payment_collection_id = c.id) as other \
         from payment_collection c where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(found) = found else {
        return Ok(None);
    };
    if !found.get::<bool, _>("open")
        || found.get::<i64, _>("orders") != 1
        || found.get::<bool, _>("other")
    {
        return Ok(None);
    }
    let at = writes::now();
    let links = writes::soft_delete_links(
        &mut tx,
        &ORDER_PAYMENT_COLLECTION,
        "payment_collection_id",
        id,
        None,
        at,
    )
    .await?;
    sqlx::query("update payment_collection set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    let sessions: Vec<String> = sqlx::query_scalar(
        "update payment_session set deleted_at = $2, updated_at = $2 \
         where payment_collection_id = $1 and deleted_at is null returning id",
    )
    .bind(id)
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    if sessions.len() > 1 {
        // Several cascaded rows: the order of their events is Medusa's, not checked.
        return Ok(None);
    }
    tx.commit().await?;
    let mut published = Published::new();
    published.link(
        &ORDER_PAYMENT_COLLECTION,
        "detached",
        ORDER_PAYMENT_COLLECTION.detached,
        &links,
    );
    published.module(
        "payment.payment-collection.deleted",
        ("payment", "payment_collection", "deleted"),
        id,
    );
    for s in &sessions {
        published.module(
            "payment.payment-session.deleted",
            ("payment", "payment_session", "deleted"),
            s,
        );
    }
    published
        .publish(events, &format!("payment collection {id} deleted"))
        .await;
    Ok(Some(writes::deleted(id, "payment-collection")))
}

/// `POST /admin/payment-collections/:id/payment-sessions` (`{ provider_id, data? }`).
pub async fn create_session(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let answer = session_answer(&state, &id, &parts, &bytes).await;
    or_forward(&state, rebuild(parts, bytes), "create payment session", answer).await
}

async fn session_answer(
    state: &Shared,
    id: &str,
    parts: &Parts,
    bytes: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(pre) = writes::prelude(state, parts, COLLECTION_CONFIG).await else {
        return Ok(None);
    };
    let Some(body) = writes::object_body(parts, bytes) else {
        return Ok(None);
    };
    if body.get("provider_id").and_then(Value::as_str) != Some(SYSTEM_PROVIDER)
        || body.keys().any(|k| k != "provider_id" && k != "data")
    {
        return Ok(None);
    }
    let data = match body.get("data") {
        None => Value::Object(Map::new()),
        Some(Value::Object(m)) if cart_update::plain_object(m) => Value::Object(m.clone()),
        Some(_) => return Ok(None),
    };
    if !is_id(id) || !readable(state, id, &pre.node).await? {
        return Ok(None);
    }
    let at = writes::now();
    let mut published = Published::new();
    let mut tx = state.db.begin().await?;
    if new_session(&mut tx, id, &data, at, &mut published)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    tx.commit().await?;
    published
        .publish(pre.events, &format!("payment session for {id} created"))
        .await;
    Ok(Some(match collection_answer(state, id, &pre.node).await? {
        Some(res) => res,
        None => writes::error(500, "unknown_error", "An unknown error occurred.".into()),
    }))
}

/// `POST /admin/payment-collections/:id/mark-as-paid` (`{ order_id, provider_id? }`; the route
/// passes `req.body`, and the workflow does not read `order_id`).
pub async fn mark_as_paid(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let answer = paid_answer(&state, &id, &parts, &bytes).await;
    or_forward(&state, rebuild(parts, bytes), "mark payment collection as paid", answer).await
}

async fn paid_answer(
    state: &Shared,
    id: &str,
    parts: &Parts,
    bytes: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(pre) = writes::prelude(state, parts, COLLECTION_CONFIG).await else {
        return Ok(None);
    };
    let Some(body) = writes::object_body(parts, bytes) else {
        return Ok(None);
    };
    let provider_ok = match body.get("provider_id") {
        None => true,
        Some(v) => v.as_str() == Some(SYSTEM_PROVIDER),
    };
    if !body.get("order_id").is_some_and(Value::is_string)
        || !provider_ok
        || body.keys().any(|k| k != "order_id" && k != "provider_id")
    {
        return Ok(None);
    }
    if !is_id(id) || !readable(state, id, &pre.node).await? {
        return Ok(None);
    }
    let at = writes::now();
    let mut published = Published::new();
    let mut tx = state.db.begin().await?;
    // `createPaymentSessionsWorkflow`: only on a collection with no session yet.
    let sessions: i64 = sqlx::query_scalar(
        "select count(*) from payment_session where payment_collection_id = $1 \
           and deleted_at is null",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if sessions != 0 {
        return Ok(None);
    }
    let Some((session_id, session_amount, currency)) =
        new_session(&mut tx, id, &Value::Object(Map::new()), at, &mut published).await?
    else {
        return Ok(None);
    };
    // `authorizePaymentSessionStep`: the system provider authorizes; a payment for the session's
    // amount; the collection authorized.
    sqlx::query(
        "update payment_session set data = '{}'::jsonb, status = 'authorized', \
           authorized_at = $2, updated_at = $2 where id = $1",
    )
    .bind(&session_id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let payment_id = new_id("pay");
    sqlx::query(
        "insert into payment (id, amount, raw_amount, currency_code, provider_id, data, \
           created_at, updated_at, payment_collection_id, payment_session_id) \
         values ($1, $2::numeric, $3, $4, $5, '{}'::jsonb, $6, $6, $7, $8)",
    )
    .bind(&payment_id)
    .bind(&session_amount)
    .bind(json!({ "value": session_amount, "precision": 20 }))
    .bind(&currency)
    .bind(SYSTEM_PROVIDER)
    .bind(at)
    .bind(id)
    .bind(&session_id)
    .execute(&mut *tx)
    .await?;
    published.module(
        "payment.payment.created",
        ("payment", "payment", "created"),
        &payment_id,
    );
    published.module(
        "payment.payment-session.updated",
        ("payment", "payment_session", "updated"),
        &session_id,
    );
    if refresh_collection(&mut tx, id, at, &mut published)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    // `capturePaymentWorkflow` with the collection's amount.
    let Some(value) = amount(&session_amount) else {
        return Ok(None);
    };
    if capture_payment(
        &mut tx,
        &payment_id,
        Some(value),
        &pre.actor,
        at,
        &mut published,
    )
    .await?
    .is_none()
    {
        return Ok(None);
    }
    tx.commit().await?;
    published.events.insert(
        0,
        workflow_event(&published, "payment.captured", json!({ "id": payment_id })),
    );
    published
        .publish(pre.events, &format!("payment collection {id} marked as paid"))
        .await;
    Ok(Some(match collection_answer(state, id, &pre.node).await? {
        Some(res) => res,
        None => writes::error(500, "unknown_error", "An unknown error occurred.".into()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_as_the_routes_take_them() {
        assert_eq!(body_amount(&json!(10)).map(|a| a.1), Some("10".into()));
        assert_eq!(body_amount(&json!(7.5)).map(|a| a.1), Some("7.5".into()));
        assert_eq!(body_amount(&json!(10.0)).map(|a| a.1), Some("10".into()));
        assert!(body_amount(&json!(0)).is_none());
        assert!(body_amount(&json!(-3)).is_none());
        assert!(body_amount(&json!(1.005)).is_none());
        assert!(body_amount(&json!("10")).is_none());
        assert!(sum(&["10".into(), "7.5".into()]).is_some_and(|d| d.to_raw().unwrap() == "17.5"));
        assert!(sum(&["x".into()]).is_none());
    }
}
