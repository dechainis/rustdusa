//! The Admin API's order reads (`@medusajs/medusa/dist/api/admin/orders`): the list, one
//! order, its preview and its changes. They share the order reader of the Store API
//! ([`crate::store::orders`]); see `rust/research/orders.md`.
//!
//! - `GET /admin/orders`: `getOrdersListWorkflow` over every order that is not a draft, ordered
//!   by id, `limit` 15 by default (the validator's), with any `fields` the reader takes (the
//!   admin query configs have no allowlist). Filters, `q`, `order` go to Medusa.
//! - `GET /admin/orders/:id`: `getOrderDetailWorkflow` with no draft filter (the admin reads
//!   drafts too); `version` (an older version of the order) goes to Medusa.
//! - `GET /admin/orders/:id/preview`: the order module's `previewOrderChange`, which for an
//!   order with no change in progress is `retrieveOrder` with the totals and no field filter: the
//!   `fields` of the query are validated but not used. An order with a change goes to Medusa.
//! - `GET /admin/orders/:id/changes`: `remoteQuery` of `order_change` filtered by the order:
//!   answered only when there is none (`{ "order_changes": [] }`, whatever the id), with no
//!   query but the default fields.
//!
//! Every route answers only the plain bearer token of a user ([`super::admin_user`]); an unknown
//! order (404) is left to Medusa.

use super::admin_user;
use crate::{
    Shared,
    store::{
        is_id, or_forward,
        orders::{self, Mode, Shape},
        plain_query, reply, take_fields, take_page,
    },
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;

pub const RETRIEVE_CONFIG: &str = "admin/orders#retrieveTransformQueryConfig";
pub const LIST_CONFIG: &str = "admin/orders#listTransformQueryConfig";

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, 15)?;
        let node = take_fields(&mut q, LIST_CONFIG);
        q.is_empty().then_some((page, node))
    });
    let answer = match parsed {
        Some((page, node)) if admin_user(&state, req.headers()).await.is_some() => async {
            let db = &state.db;
            let count: i64 = sqlx::query_scalar(
                "select count(*) from \"order\" where deleted_at is null and is_draft_order = false",
            )
            .fetch_one(db)
            .await?;
            let ids: Vec<String> = sqlx::query_scalar(
                "select id from \"order\" where deleted_at is null and is_draft_order = false \
                 order by id limit $1 offset $2",
            )
            .bind(page.limit)
            .bind(page.offset)
            .fetch_all(db)
            .await?;
            let Some(rows) = orders::page(db, &ids, &node, &orders::defaults(LIST_CONFIG)).await?
            else {
                return Ok(None);
            };
            Ok(reply(
                StatusCode::OK,
                json!({ "orders": rows, "count": count, "offset": page.offset, "limit": page.limit }),
            ))
        }
        .await,
        _ => Ok(None),
    };
    or_forward(&state, req, "admin orders", answer).await
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let shape = plain_query(req.uri().query())
        .and_then(|mut q| {
            let node = take_fields(&mut q, RETRIEVE_CONFIG);
            q.is_empty().then_some(node)
        })
        .and_then(|node| Shape::of(&node, &orders::defaults(RETRIEVE_CONFIG)));
    let answer = match shape {
        Some(shape) if is_id(&id) && admin_user(&state, req.headers()).await.is_some() => {
            orders::read(&state.db, &id, shape, Mode::Detail, true)
                .await
                .map(|found| {
                    found.and_then(|order| reply(StatusCode::OK, json!({ "order": order })))
                })
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin order", answer).await
}

/// The preview ignores `fields`, but the validator still parses it: only a request with no
/// query, or one with nothing but `fields` the reader would accept, is answered.
pub async fn preview(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let valid = plain_query(req.uri().query())
        .and_then(|mut q| {
            let node = take_fields(&mut q, RETRIEVE_CONFIG);
            q.is_empty().then_some(node)
        })
        .is_some_and(|node| Shape::of(&node, &orders::defaults(RETRIEVE_CONFIG)).is_some());
    let answer = if valid && is_id(&id) && admin_user(&state, req.headers()).await.is_some() {
        orders::preview(&state.db, &id)
            .await
            .map(|found| found.and_then(|order| reply(StatusCode::OK, json!({ "order": order }))))
    } else {
        Ok(None)
    };
    or_forward(&state, req, "admin order preview", answer).await
}

pub async fn changes(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let plain = req.uri().query().is_none_or(str::is_empty);
    let answer = if plain && is_id(&id) && admin_user(&state, req.headers()).await.is_some() {
        async {
            let count: i64 = sqlx::query_scalar(
                "select count(*) from order_change where order_id = $1 and deleted_at is null",
            )
            .bind(&id)
            .fetch_one(&state.db)
            .await?;
            Ok(if count == 0 {
                reply(StatusCode::OK, json!({ "order_changes": [] }))
            } else {
                None
            })
        }
        .await
    } else {
        Ok(None)
    };
    or_forward(&state, req, "admin order changes", answer).await
}
