//! `GET /store/collections` and `GET /store/collections/:id`, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/store/collections`), with any `fields` the route allows.
//!
//! Read from Medusa's SQL log: collections not deleted, newest first (`order by created_at desc`,
//! the validator's `-created_at`), default limit 10. The list takes `limit`, `offset`, one
//! `handle` and `fields`.
//!
//! When `fields` asks for `products`, the answer is built here only when no product at all
//! points at the returned collections, so `products` is `[]` whatever Medusa's published-products
//! rules; otherwise the request goes to Medusa, which serializes the products.

use super::{Page, answerable, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, fields::Node, graph::Graph, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;

const DEFAULT_LIMIT: i64 = 10;

struct Filter {
    page: Page,
    handle: Option<String>,
    node: Node,
}

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let answer = match parse_list(req.uri().query()) {
        Some(f) if answerable(&state, req.headers()).await => list_page(&state.db, f).await,
        _ => Ok(None),
    };
    or_forward(&state, req, "collections", answer).await
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, "store/collections#retrieveTransformQueryConfig");
        q.is_empty().then_some(node)
    });
    let answer = match node {
        Some(node) if answerable(&state, req.headers()).await => one(&state.db, id, &node).await,
        _ => Ok(None),
    };
    or_forward(&state, req, "collection", answer).await
}

fn parse_list(raw: Option<&str>) -> Option<Filter> {
    let mut q = plain_query(raw)?;
    let page = take_page(&mut q, DEFAULT_LIMIT)?;
    let node = take_fields(&mut q, "store/collections#listTransformQueryConfig");
    let handle = q.remove("handle");
    (q.is_empty() && handle.as_deref() != Some("")).then_some(Filter { page, handle, node })
}

async fn list_page(db: &sqlx::PgPool, f: Filter) -> Result<Option<Response>, sqlx::Error> {
    let wh = if f.handle.is_some() {
        "deleted_at is null and handle = $1"
    } else {
        "deleted_at is null"
    };
    let count_sql = format!("select count(*) from product_collection where {wh}");
    let mut count_q = sqlx::query_scalar::<_, i64>(&count_sql);
    let ids_sql = format!(
        "select id from product_collection where {wh} order by created_at desc limit {} offset {}",
        f.page.limit, f.page.offset
    );
    let mut ids_q = sqlx::query_scalar::<_, String>(&ids_sql);
    if let Some(h) = &f.handle {
        count_q = count_q.bind(h);
        ids_q = ids_q.bind(h);
    }
    let (count, ids) = tokio::try_join!(count_q.fetch_one(db), ids_q.fetch_all(db))?;
    let Some(collections) = collections(db, &ids, &f.node).await? else {
        return Ok(None);
    };
    Ok(reply(
        StatusCode::OK,
        json!({
            "collections": collections,
            "count": count,
            "offset": f.page.offset,
            "limit": f.page.limit,
        }),
    ))
}

async fn one(db: &sqlx::PgPool, id: String, node: &Node) -> Result<Option<Response>, sqlx::Error> {
    let found: Option<String> = sqlx::query_scalar(
        "select id from product_collection where deleted_at is null and id = $1",
    )
    .bind(&id)
    .fetch_optional(db)
    .await?;
    let Some(found) = found else {
        return Ok(Some(medusa_http::not_found(format!(
            "Collection with id: {id} was not found"
        ))));
    };
    let Some(mut found) = collections(db, &[found], node).await? else {
        return Ok(None);
    };
    Ok(found
        .pop()
        .and_then(|collection| reply(StatusCode::OK, json!({ "collection": collection }))))
}

async fn collections(
    db: &sqlx::PgPool,
    ids: &[String],
    node: &Node,
) -> Result<Option<Vec<serde_json::Value>>, sqlx::Error> {
    if node.child("products").is_some() || node.fields.iter().any(|f| f == "products") {
        let linked: bool = sqlx::query_scalar(
            "select exists(select 1 from product where collection_id = any($1))",
        )
        .bind(ids)
        .fetch_one(db)
        .await?;
        if linked {
            return Ok(None);
        }
    }
    Graph::new(db, "product")
        .fetch("ProductCollection", ids, node)
        .await
}

#[cfg(test)]
mod tests {
    use super::parse_list;

    #[test]
    fn storefront_queries() {
        let f = parse_list(Some("limit=100&offset=0")).unwrap();
        assert_eq!(f.page.limit, 100);
        let f = parse_list(Some("handle=verano&fields=%2Aproducts")).unwrap();
        assert!(f.node.child("products").is_some() && f.handle.as_deref() == Some("verano"));
        for q in ["q=x", "order=title", "id=pcol_1", "handle="] {
            assert!(parse_list(Some(q)).is_none(), "{q}");
        }
    }
}
