//! `GET /store/return-reasons` and `GET /store/return-reasons/:id`, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/store/return-reasons`), with any `fields` the route allows.
//!
//! Return reasons live in the order module. Both routes go through Medusa's `remoteQuery` with no
//! filter of their own: reasons not deleted, ordered by `id`, `limit` 20 by default. The rest is
//! the generic reader ([`crate::graph`]), parent and children included.
//!
//! Kept on purpose: `GET /store/return-reasons/<unknown id>` answers **`200 {}`**, not 404: the
//! route writes `res.json({ return_reason })` with whatever the query found (`undefined`).
//! Filters (`id`, `value`, `q`, `order`...) go to Medusa.

use super::{Page, answerable, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, fields::Node, graph::Graph};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;

const DEFAULT_LIMIT: i64 = 20;
const MODULE: &str = "order";
const ENTITY: &str = "ReturnReason";

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, DEFAULT_LIMIT)?;
        let node = take_fields(&mut q, "store/return-reasons#listTransformQueryConfig");
        q.is_empty().then_some((page, node))
    });
    let answer = match parsed {
        Some((page, node)) if answerable(&state, req.headers()).await => {
            list_page(&state.db, page, &node).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "return reasons", answer).await
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, "store/return-reasons#retrieveTransformQueryConfig");
        q.is_empty().then_some(node)
    });
    let answer = match node {
        Some(node) if answerable(&state, req.headers()).await => one(&state.db, id, &node).await,
        _ => Ok(None),
    };
    or_forward(&state, req, "return reason", answer).await
}

async fn list_page(
    db: &sqlx::PgPool,
    page: Page,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let ids_sql = format!(
        "select id from return_reason where deleted_at is null order by id asc limit {} offset {}",
        page.limit, page.offset
    );
    let ids = sqlx::query_scalar::<_, String>(&ids_sql).fetch_all(db);
    let count =
        sqlx::query_scalar::<_, i64>("select count(*) from return_reason where deleted_at is null")
            .fetch_one(db);
    let (ids, count) = tokio::try_join!(ids, count)?;
    let Some(reasons) = Graph::new(db, MODULE).fetch(ENTITY, &ids, node).await? else {
        return Ok(None);
    };
    Ok(reply(
        StatusCode::OK,
        json!({ "return_reasons": reasons, "count": count, "offset": page.offset, "limit": page.limit }),
    ))
}

async fn one(db: &sqlx::PgPool, id: String, node: &Node) -> Result<Option<Response>, sqlx::Error> {
    let found: Option<String> =
        sqlx::query_scalar("select id from return_reason where deleted_at is null and id = $1")
            .bind(&id)
            .fetch_optional(db)
            .await?;
    // `res.json({ return_reason: undefined })`.
    let Some(found) = found else {
        return Ok(reply(StatusCode::OK, json!({})));
    };
    let Some(mut reasons) = Graph::new(db, MODULE).fetch(ENTITY, &[found], node).await? else {
        return Ok(None);
    };
    Ok(reasons
        .pop()
        .and_then(|reason| reply(StatusCode::OK, json!({ "return_reason": reason }))))
}
