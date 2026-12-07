//! `GET /store/return-reasons` and `GET /store/return-reasons/:id`, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/store/return-reasons`), with any `fields` the route allows.
//!
//! Return reasons live in the order module. Both routes go through Medusa's `remoteQuery` with no
//! filter of their own: reasons not deleted, ordered by `id`, `limit` 20 by default. The rest is
//! the generic reader ([`crate::graph`]), parent and children included.
//!
//! Kept on purpose: `GET /store/return-reasons/<unknown id>` answers **`200 {}`**, not 404: the
//! route writes `res.json({ return_reason })` with whatever the query found (`undefined`).
//! The list takes `limit` (`0` answers no rows and the count), `offset`, `order` on one plain
//! column (no tie breaker, as Medusa adds none: tied rows go to Medusa) and `fields`; its
//! refusals (an unknown key) are [`super::store_depth`]'s. Filters go to Medusa.

use super::{Page, answerable, or_forward, plain_query, reply, take_fields};
use crate::{Shared, fields::Node, graph::Graph, query_filters};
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
    // `limit` (a `0` included), `offset`, `order` on one plain column and `fields`, as
    // `crate::query_filters` takes them; filters go to Medusa.
    let parsed = query_filters::parse(req.uri().query()).and_then(|mut q| {
        let page = query_filters::take_page(&mut q, DEFAULT_LIMIT)?;
        let order = match query_filters::take_text(&mut q, "order").ok()? {
            Some(o) => Some(query_filters::order_by(
                crate::model::entity(MODULE, ENTITY),
                &o,
                Some("t"),
            )?),
            None => None,
        };
        let fields = query_filters::take_text(&mut q, "fields").ok()?;
        let node = crate::fields::tree(&crate::fields::select(
            fields.as_deref(),
            crate::model::route("store/return-reasons#listTransformQueryConfig"),
        ));
        q.is_empty().then_some((page, order, node))
    });
    let answer = match parsed {
        Some((page, order, node)) if answerable(&state, req.headers()).await => {
            list_page(&state.db, page, order, &node).await
        }
        _ => Ok(None),
    };
    super::store_depth::or_refuse(
        &state,
        super::store_depth::Read::ReturnReasons,
        req,
        "return reasons",
        answer,
    )
    .await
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

/// One page of live reasons, ordered by `id` or by `order` (rows tied on it go to Medusa).
async fn list_page(
    db: &sqlx::PgPool,
    page: Page,
    order: Option<(String, String)>,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let Some((ids, count)) = query_filters::page_ids(
        db,
        "return_reason",
        "t.deleted_at is null",
        &[],
        &query_filters::Where::default(),
        order.as_ref(),
        &page,
    )
    .await?
    else {
        return Ok(None);
    };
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
