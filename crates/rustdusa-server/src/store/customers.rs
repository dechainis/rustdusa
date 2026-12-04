//! `GET /store/customers/me`, as Medusa 2.23 answers it
//! (`@medusajs/medusa/dist/api/store/customers/me`): the logged-in customer with their addresses.
//!
//! Answered here for a valid bearer token of a customer (see [`crate::auth`]), with any `fields`
//! the route allows, through the generic reader ([`crate::graph`]). A token whose customer no
//! longer exists answers Medusa's 404; `orders` (another module) goes to Medusa.

use super::{answerable, or_forward, plain_query, reply, take_fields};
use crate::{Shared, auth, fields::Node, graph::Graph, medusa_http};
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;

pub async fn me(State(state): State<Shared>, req: Request<Body>) -> Response {
    let customer = auth::bearer(req.headers(), state.jwt_secret.as_deref(), "customer");
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, "store/customers#retrieveTransformQueryConfig");
        q.is_empty().then_some(node)
    });
    let answer = match (customer, node) {
        (Some(who), Some(node)) if answerable(&state, req.headers()).await => {
            retrieve(&state.db, &who.actor_id, &node).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "customer", answer).await
}

async fn retrieve(
    db: &sqlx::PgPool,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let found: Option<String> =
        sqlx::query_scalar("select id from customer where deleted_at is null and id = $1")
            .bind(id)
            .fetch_optional(db)
            .await?;
    let Some(found) = found else {
        return Ok(Some(medusa_http::not_found(format!(
            "Customer with id: {id} was not found"
        ))));
    };
    let Some(mut customers) = Graph::new(db, "customer")
        .fetch("Customer", &[found], node)
        .await?
    else {
        return Ok(None);
    };
    Ok(customers
        .pop()
        .and_then(|customer| reply(StatusCode::OK, json!({ "customer": customer }))))
}
