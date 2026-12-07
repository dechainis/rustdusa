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
//! Every route answers only the plain bearer token of a user ([`super::admin_user`]). The
//! detail answers the 404 of an unknown or deleted order (with a query the reader takes); the
//! other routes leave it to Medusa.

use super::admin_user;
use crate::{
    Shared, query_filters,
    store::{
        is_id, or_forward,
        orders::{self, Mode, Shape},
        plain_query, reply, take_fields,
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
    // Filters and `order` as `crate::query_filters` takes them for this route.
    let parsed = query_filters::parse(req.uri().query()).and_then(|mut q| {
        let spec = query_filters::spec(LIST_CONFIG)?;
        let list =
            query_filters::list_query(&mut q, spec, LIST_CONFIG, ("order", "Order"), 15, 1)?;
        q.is_empty().then_some(list)
    });
    let answer = match parsed {
        Some((page, order, node, filters)) if admin_user(&state, req.headers()).await.is_some() => async {
            let db = &state.db;
            let Some((ids, count)) = query_filters::page_ids(
                db,
                "order",
                "t.deleted_at is null and t.is_draft_order = false",
                &[],
                &filters,
                order.as_ref(),
                &page,
            )
            .await?
            else {
                return Ok(None);
            };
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
            async {
                if let Some(order) = orders::read(&state.db, &id, shape, Mode::Detail, true).await?
                {
                    return Ok(reply(StatusCode::OK, json!({ "order": order })));
                }
                // `getOrderDetailWorkflow`'s `useRemoteQueryStep` (`throw_if_key_not_found`):
                // an order that does not exist or is deleted, drafts included.
                let live: bool = sqlx::query_scalar(
                    "select exists(select 1 from \"order\" where id = $1 and deleted_at is null)",
                )
                .bind(&id)
                .fetch_one(&state.db)
                .await?;
                Ok((!live)
                    .then(|| crate::medusa_http::not_found(format!("Order id not found: {id}"))))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin order", answer).await
}

/// `AdminGetOrdersOrderParams` without its `version` (a `z.preprocess`, which the generated
/// `Q_ORDER` cannot judge): a query naming `version` is declined before this runs.
static PREVIEW_QUERY: crate::validation::Object = crate::validation::Object {
    fields: &[(
        "fields",
        crate::validation::Kind::Optional(&crate::validation::Kind::Str(&[])),
    )],
    extra: crate::validation::Extra::Strip,
    checks: &[],
};

/// The preview ignores `fields`, but the validator still parses it: only a request with no
/// query, or one with nothing but `fields` the reader would accept, is answered. A query the
/// validator refuses (an unknown key) is its 400; a missing order is `retrieveOrder`'s 404
/// (`Order with id: <id> was not found`), whatever valid `fields` came with it.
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
    let query = req.uri().query();
    let checked = if query.is_some_and(|q| q.split('&').any(|p| p.split('=').next() == Some("version"))) {
        crate::validation::Outcome::Unknown
    } else {
        crate::validation::check_query(query, &PREVIEW_QUERY)
    };
    let admin = is_id(&id) && admin_user(&state, req.headers()).await.is_some();
    let answer = match checked {
        crate::validation::Outcome::Invalid(refusal) if admin => Ok(Some(refusal)),
        _ if admin && (valid || crate::order_changes::refusal_query(query, &PREVIEW_QUERY)) => async {
            let exists: bool = sqlx::query_scalar(
                "select exists (select 1 from \"order\" where id = $1 and deleted_at is null)",
            )
            .bind(&id)
            .fetch_one(&state.db)
            .await?;
            if !exists {
                return Ok(Some(crate::medusa_http::not_found(format!(
                    "Order with id: {id} was not found"
                ))));
            }
            if !valid {
                return Ok(None);
            }
            super::order_edit_confirm::preview(&state.db, &id)
                .await
                .map(|found| found.and_then(|order| reply(StatusCode::OK, json!({ "order": order }))))
        }
        .await,
        _ => Ok(None),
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
