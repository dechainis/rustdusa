//! `GET /store/orders`, as Medusa 2.23 answers it (`@medusajs/medusa/dist/api/store/orders`),
//! for a logged-in customer who has no order yet.
//!
//! The route runs `getOrdersListWorkflow` over the customer's orders (`customer_id` the token's
//! actor, `is_draft_order` false, not deleted). An order's answer needs the order module's
//! versioned items, its stored summary, `decorateOrderTotals` and the payment and fulfillment
//! statuses the workflow works out: none of that is ported, so a customer with any order is left
//! to Medusa. With none, the answer does not depend on `fields`: an empty page with its `count`,
//! `offset` and `limit` (default 50).
//!
//! Answered for a bearer token of a customer (see [`crate::auth`]) with only `fields`, `limit`
//! and `offset`. Filters (`id`, `status`, `$and`...), `order` and other credentials go to Medusa.
//! `GET /store/orders/:id` is not ported (see `rust/research/store-reads.md`).

use super::{answerable, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, auth};
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let customer = auth::bearer(req.headers(), state.jwt_secret.as_deref(), "customer");
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, 50)?;
        // Parsed only so that `fields` is a parameter this route takes: with no order to
        // write, the answer has none of them.
        take_fields(&mut q, "store/orders#listTransformQueryConfig");
        q.is_empty().then_some(page)
    });
    let answer =
        match (customer, parsed) {
            (Some(who), Some(page)) if answerable(&state, req.headers()).await => async {
                let count: i64 = sqlx::query_scalar(
                    "select count(*) from \"order\" where deleted_at is null \
                     and is_draft_order = false and customer_id = $1",
                )
                .bind(&who.actor_id)
                .fetch_one(&state.db)
                .await?;
                if count > 0 {
                    return Ok(None);
                }
                Ok(reply(
                    StatusCode::OK,
                    json!({ "orders": [], "count": 0, "offset": page.offset, "limit": page.limit }),
                ))
            }
            .await,
            _ => Ok(None),
        };
    or_forward(&state, req, "orders", answer).await
}
