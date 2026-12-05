//! `POST /store/shipping-options/:id/calculate`, as Medusa 2.23 answers it with its own manual
//! fulfillment provider (`@medusajs/medusa/dist/api/store/shipping-options/[id]/calculate`,
//! `calculateShippingOptionsPricesWorkflow` in `@medusajs/core-flows`, `@medusajs/fulfillment-
//! manual`).
//!
//! The workflow reads the option, the cart and the option's stock location, then asks the
//! option's provider for a price. The manual provider (`manual_manual`, the only one a plain
//! Medusa has) cannot calculate: its `calculatePrice` throws a plain `Error`. An unknown (or
//! soft-deleted) option gets no price either, and the route then fails on the missing option; a
//! missing cart fails the workflow first. Each way the answer is Medusa's generic error,
//! `500 {"code":"unknown_error","type":"unknown_error","message":"An unknown error occurred."}`,
//! and nothing is written.
//!
//! Answered here for that 500: an option that does not exist or whose provider is
//! `manual_manual`, a body `StoreCalculateShippingOptionPrice` accepts (`cart_id` a non-empty
//! string, `data` an object; no other key: the body validator is strict), a JSON content type
//! and no query string. An option of any other provider (it may calculate), `fields`, and every
//! body error go to Medusa.

use super::{answerable, or_forward};
use crate::{Shared, auth_routes, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Value, json};

/// The manual provider's id: `manual` registered under the `manual` identifier.
const MANUAL: &str = "manual_manual";

pub async fn calculate(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({ "type": "invalid_data", "message": "request body could not be read" }),
        );
    };
    let answer = if parts.uri.query().is_none()
        && auth_routes::is_json(&parts.headers)
        && valid_body(&bytes)
        && answerable(&state, &parts.headers).await
    {
        unknown_error(&state.db, &id).await
    } else {
        Ok(None)
    };
    let req = Request::from_parts(parts, Body::from(bytes));
    or_forward(&state, req, "calculate shipping option", answer).await
}

/// `StoreCalculateShippingOptionPrice`: `{ cart_id: string, data?: record }`, strict.
fn valid_body(body: &[u8]) -> bool {
    let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    m.keys().all(|k| k == "cart_id" || k == "data")
        && m.get("cart_id")
            .and_then(Value::as_str)
            .is_some_and(|c| !c.is_empty())
        && m.get("data").is_none_or(|d| {
            d.as_object()
                .is_some_and(|d| !d.contains_key("__proto__"))
        })
}

async fn unknown_error(db: &sqlx::PgPool, id: &str) -> Result<Option<Response>, sqlx::Error> {
    let provider: Option<String> = sqlx::query_scalar(
        "select provider_id from shipping_option where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    if provider.is_some_and(|p| p != MANUAL) {
        return Ok(None);
    }
    Ok(Some(medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({
            "code": "unknown_error",
            "type": "unknown_error",
            "message": "An unknown error occurred.",
        }),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies() {
        assert!(valid_body(br#"{"cart_id":"cart_1"}"#));
        assert!(valid_body(br#"{"cart_id":"cart_1","data":{"a":1}}"#));
        assert!(!valid_body(br#"{"cart_id":""}"#));
        assert!(!valid_body(br#"{"cart_id":"c","extra":1}"#));
        assert!(!valid_body(br#"{"cart_id":"c","data":null}"#));
        assert!(!valid_body(br#"{"cart_id":"c","data":[1]}"#));
        assert!(!valid_body(br#"{"data":{}}"#));
        assert!(!valid_body(b"[]"));
    }
}
