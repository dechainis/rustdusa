//! `POST /store/payment-collections/:id/payment-sessions/:session_id` (`{ client_data }`), as
//! Medusa 2.23 answers it with its system payment provider
//! (`@medusajs/medusa/dist/api/store/payment-collections/[id]/payment-sessions/[session_id]`,
//! `updatePaymentSessionClientDataWorkflow` in `@medusajs/core-flows`, the payment module's
//! `updatePaymentSession`). Notes: `rust/research/payments.md`.
//!
//! The workflow reads the session, refuses one of another collection (`404 Payment session with
//! id: <session> was not found in payment collection <collection>`) or one that is not
//! `pending`, `requires_more` or `error` (`400 not_allowed ... can't be updated because its
//! status is <status>`), then asks the provider to update it with
//! `data = { ...session.data, client: client_data }` and stores what the provider answers. The
//! system provider answers `{ data: {} }`, and the module's update merges object properties
//! (`mergeObjectProperties`), so `data` keeps its old value: the client data is dropped. The
//! update also sets `metadata` to `undefined` (it is not in the input), so a session's `{}`
//! becomes `NULL`, with `updated_at` and `payment.payment-session.updated`; once it is `NULL`
//! nothing changes, and MikroORM writes nothing and publishes no event. The route answers the
//! collection with the request's `fields` (`refetchPaymentCollection`).
//!
//! Answered here: both refusals, and the update of a system provider session whose `metadata`
//! is `{}` or `NULL`, whose currency is lower case and whose amount a JavaScript number holds
//! (so the amount and currency the update writes back are the same), for a request with no
//! credentials or a customer's token (the route does not read the actor) with a body of exactly
//! `{ client_data: <object> }` and no query string (see [`fields_allowed`]). Other providers (their
//! sessions live outside Postgres), other metadata, and the rest go to Medusa; the body's 400s are
//! [`super::cart_depth`]'s.

use super::payment_collections::{
    SYSTEM_PROVIDER, collection, module_event, now, plain_request, prints_as, publish,
};
use super::{answerable, is_id};
use crate::{Shared, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Value, json};
use sqlx::Row;

/// `UPDATABLE_STATUSES` of `validatePaymentSessionUpdateStep`.
const UPDATABLE: [&str; 3] = ["pending", "requires_more", "error"];

pub async fn update(
    State(state): State<Shared>,
    Path((collection_id, session_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({ "type": "invalid_data", "message": "request body could not be read" }),
        );
    };
    let answer = update_session(
        &state,
        &collection_id,
        &session_id,
        &parts.headers,
        parts.uri.query(),
        &bytes,
    )
    .await;
    let req = Request::from_parts(parts, Body::from(bytes));
    super::cart_depth::or_refuse(
        &state,
        super::cart_depth::Route::UpdateSession,
        req,
        "update payment session",
        answer,
    )
    .await
}

/// Only the route's default fields are answered here. With `fields=id,payment_sessions.data`
/// Medusa writes each session's `id` after its `data` (the ORM always loads the key) where the
/// generic reader writes only `data` (`scenarios/store-rest.json`), and with a field the route
/// does not allow its answer differs again: requests with `fields` go to Medusa (before any
/// write).
fn fields_allowed(query: Option<&str>) -> bool {
    super::plain_query(query).is_some_and(|q| !q.contains_key("fields"))
}

/// `StoreUpdatePaymentSession`: `{ client_data: record }`, strict.
fn valid_body(body: &[u8]) -> bool {
    let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    m.len() == 1
        && m.get("client_data")
            .and_then(Value::as_object)
            .is_some_and(|c| !c.contains_key("__proto__"))
}

async fn update_session(
    state: &Shared,
    collection_id: &str,
    session_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(node) = plain_request(state, headers, query, true) else {
        return Ok(None);
    };
    if !fields_allowed(query) {
        return Ok(None);
    }
    if !valid_body(body)
        || !is_id(collection_id)
        || !is_id(session_id)
        || !answerable(state, headers).await
    {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    let found = sqlx::query(
        "select payment_collection_id, status, provider_id, currency_code, amount::text as amount, \
           raw_amount, metadata \
         from payment_session where id = $1 and deleted_at is null for update",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(found) =
        found.filter(|s| s.get::<String, _>("payment_collection_id") == collection_id)
    else {
        return Ok(Some(medusa_http::not_found(format!(
            "Payment session with id: {session_id} was not found in payment collection \
             {collection_id}"
        ))));
    };
    let status: String = found.get("status");
    if !UPDATABLE.contains(&status.as_str()) {
        return Ok(Some(medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({
                "type": "not_allowed",
                "message": format!(
                    "Payment session with id: {session_id} can't be updated because its status \
                     is {status}"
                ),
            }),
        )));
    }
    if found.get::<String, _>("provider_id") != SYSTEM_PROVIDER {
        return Ok(None);
    }
    // The amount and currency go back through a JavaScript number and `normalizeCurrencyCode`:
    // only sessions where that writes the same values are taken.
    let currency: String = found.get("currency_code");
    let amount: String = found.get("amount");
    let raw: Value = found.get("raw_amount");
    let same_amount = raw
        .get("value")
        .and_then(Value::as_str)
        .is_some_and(|value| {
            prints_as(&amount, value) && raw == json!({ "value": value, "precision": 20 })
        });
    if currency != currency.to_lowercase() || !same_amount {
        return Ok(None);
    }
    let changed = match found.get::<Option<Value>, _>("metadata") {
        None | Some(Value::Null) => false,
        Some(Value::Object(m)) if m.is_empty() => true,
        Some(_) => return Ok(None),
    };
    if changed {
        sqlx::query("update payment_session set metadata = null, updated_at = $2 where id = $1")
            .bind(session_id)
            .bind(now())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if changed {
        let group = ulid::Ulid::new().to_string();
        let event = module_event(
            "payment.payment-session.updated",
            session_id,
            ("payment", "payment_session", "updated"),
            &group,
        );
        publish(
            state,
            vec![event],
            &format!("payment session {session_id} updated"),
        )
        .await;
    }
    // When the reader declines, Medusa answers the same request: run again, it changes nothing.
    collection(&state.db, collection_id, &node).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies() {
        assert!(valid_body(br#"{"client_data":{}}"#));
        assert!(valid_body(br#"{"client_data":{"a":{"b":1}}}"#));
        assert!(!valid_body(br#"{"client_data":[]}"#));
        assert!(!valid_body(br#"{"client_data":null}"#));
        assert!(!valid_body(br#"{"client_data":{},"x":1}"#));
        assert!(!valid_body(br#"{}"#));
    }
}
