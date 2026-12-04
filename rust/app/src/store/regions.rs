//! `GET /store/regions` and `GET /store/regions/:id`, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/store/regions`), with any `fields` the route allows.
//!
//! Read from Medusa's SQL log: regions not deleted, ordered by `id`; the rest is the generic
//! reader ([`crate::graph`]). `limit`, `offset` and `fields` are taken on the list, `fields` on
//! the retrieve; filters and `q` go to Medusa, as do `payment_providers` (another module).

use super::{Page, answerable, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, fields::Node, graph::Graph, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;

const DEFAULT_LIMIT: i64 = 50;

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, DEFAULT_LIMIT)?;
        let node = take_fields(&mut q, "store/regions#listTransformQueryConfig");
        q.is_empty().then_some((page, node))
    });
    let answer = match parsed {
        Some((page, node)) if answerable(&state, req.headers()).await => {
            list_page(&state.db, page, &node).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "regions", answer).await
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, "store/regions#retrieveTransformQueryConfig");
        q.is_empty().then_some(node)
    });
    let answer = match node {
        Some(node) if answerable(&state, req.headers()).await => one(&state.db, id, &node).await,
        _ => Ok(None),
    };
    or_forward(&state, req, "region", answer).await
}

async fn list_page(
    db: &sqlx::PgPool,
    page: Page,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let ids_sql = format!(
        "select id from region where deleted_at is null order by id asc limit {} offset {}",
        page.limit, page.offset
    );
    let ids = sqlx::query_scalar::<_, String>(&ids_sql).fetch_all(db);
    let count =
        sqlx::query_scalar::<_, i64>("select count(*) from region where deleted_at is null")
            .fetch_one(db);
    let (ids, count) = tokio::try_join!(ids, count)?;
    let Some(regions) = Graph::new(db, "region").fetch("Region", &ids, node).await? else {
        return Ok(None);
    };
    Ok(reply(
        StatusCode::OK,
        json!({ "regions": regions, "count": count, "offset": page.offset, "limit": page.limit }),
    ))
}

async fn one(db: &sqlx::PgPool, id: String, node: &Node) -> Result<Option<Response>, sqlx::Error> {
    let found: Option<String> =
        sqlx::query_scalar("select id from region where deleted_at is null and id = $1")
            .bind(&id)
            .fetch_optional(db)
            .await?;
    let Some(found) = found else {
        return Ok(Some(medusa_http::not_found(format!(
            "Region with id: {id} was not found"
        ))));
    };
    let Some(mut regions) = Graph::new(db, "region")
        .fetch("Region", &[found], node)
        .await?
    else {
        return Ok(None);
    };
    Ok(regions
        .pop()
        .and_then(|region| reply(StatusCode::OK, json!({ "region": region }))))
}
