//! `GET /store/customers/me`, `/store/customers/me/addresses` and `/addresses/:id`, as Medusa
//! 2.23 answers them (`@medusajs/medusa/dist/api/store/customers/me`): the logged-in customer
//! and their addresses (not deleted, ordered by `id`).
//!
//! Answered here for a valid bearer token of a customer (see [`crate::auth`]), with any `fields`
//! the route allows, through the generic reader ([`crate::graph`]). A token whose customer no
//! longer exists answers Medusa's 404; `orders` (another module) goes to Medusa.

use super::{answerable, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, auth, fields::Node, graph::Graph, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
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

pub async fn addresses(State(state): State<Shared>, req: Request<Body>) -> Response {
    let customer = auth::bearer(req.headers(), state.jwt_secret.as_deref(), "customer");
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, 50)?;
        let node = take_fields(&mut q, "store/customers#listAddressesTransformQueryConfig");
        q.is_empty().then_some((page, node))
    });
    let answer = match (customer, parsed) {
        (Some(who), Some((page, node))) if answerable(&state, req.headers()).await => {
            let db = &state.db;
            let ids_sql = format!(
                "select id from customer_address where deleted_at is null and customer_id = $1 \
                 order by id asc limit {} offset {}",
                page.limit, page.offset
            );
            async {
                let (ids, count) = tokio::try_join!(
                    sqlx::query_scalar::<_, String>(&ids_sql)
                        .bind(&who.actor_id)
                        .fetch_all(db),
                    sqlx::query_scalar::<_, i64>(
                        "select count(*) from customer_address \
                         where deleted_at is null and customer_id = $1"
                    )
                    .bind(&who.actor_id)
                    .fetch_one(db)
                )?;
                let found = Graph::new(db, "customer")
                    .fetch("CustomerAddress", &ids, &node)
                    .await?;
                Ok(found.and_then(|addresses| {
                    reply(
                        StatusCode::OK,
                        json!({
                            "addresses": addresses,
                            "count": count,
                            "offset": page.offset,
                            "limit": page.limit,
                        }),
                    )
                }))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "addresses", answer).await
}

pub async fn address(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let customer = auth::bearer(req.headers(), state.jwt_secret.as_deref(), "customer");
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(
            &mut q,
            "store/customers#retrieveAddressTransformQueryConfig",
        );
        q.is_empty().then_some(node)
    });
    let answer = match (customer, node) {
        (Some(who), Some(node)) if answerable(&state, req.headers()).await => {
            let db = &state.db;
            async {
                // Another customer's address is not found, as for Medusa.
                let found: Option<String> = sqlx::query_scalar(
                    "select id from customer_address \
                     where deleted_at is null and id = $1 and customer_id = $2",
                )
                .bind(&id)
                .bind(&who.actor_id)
                .fetch_optional(db)
                .await?;
                let Some(found) = found else {
                    return Ok(Some(medusa_http::not_found(format!(
                        "Address with id: {id} was not found"
                    ))));
                };
                let items = Graph::new(db, "customer")
                    .fetch("CustomerAddress", &[found], &node)
                    .await?;
                Ok(items
                    .and_then(|mut items| items.pop())
                    .and_then(|address| reply(StatusCode::OK, json!({ "address": address }))))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "address", answer).await
}
