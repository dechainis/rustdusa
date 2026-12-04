//! `GET /store/collections` and `GET /store/collections/:id`, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/store/collections`).
//!
//! Read from Medusa's SQL log: collections not deleted, newest first (`order by created_at desc`,
//! the validator's `-created_at`), default limit 10.
//!
//! The list takes `limit`, `offset`, one `handle`, and `fields=*products` (the storefront's
//! collection page). With `*products` the answer is built here only when no product at all points
//! at the returned collections, so `products` is `[]` whatever Medusa's published-products rules;
//! otherwise the request goes to Medusa, which serializes the products.

use super::{Page, answerable, opt_str, or_forward, plain_query, take_page, ts};
use crate::{Shared, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Row, postgres::PgRow};

const DEFAULT_LIMIT: i64 = 10;
const SELECT: &str =
    "select id, title, handle, external_id, created_at, updated_at from product_collection";

struct Filter {
    page: Page,
    handle: Option<String>,
    products: bool,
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
    let answer = if req.uri().query().is_none() && answerable(&state, req.headers()).await {
        one(&state.db, id).await
    } else {
        Ok(None)
    };
    or_forward(&state, req, "collection", answer).await
}

fn parse_list(raw: Option<&str>) -> Option<Filter> {
    let mut q = plain_query(raw)?;
    let page = take_page(&mut q, DEFAULT_LIMIT)?;
    let mut f = Filter {
        page,
        handle: None,
        products: false,
    };
    for (k, v) in q {
        match k.as_str() {
            "handle" if !v.is_empty() => f.handle = Some(v),
            "fields" if v == "*products" => f.products = true,
            _ => return None,
        }
    }
    Some(f)
}

async fn list_page(db: &sqlx::PgPool, f: Filter) -> Result<Option<Response>, sqlx::Error> {
    let wh = if f.handle.is_some() {
        "deleted_at is null and handle = $1"
    } else {
        "deleted_at is null"
    };
    let count_sql = format!("select count(*) from product_collection where {wh}");
    let mut count_q = sqlx::query_scalar::<_, i64>(&count_sql);
    let page_sql = format!(
        "{SELECT} where {wh} order by created_at desc limit {} offset {}",
        f.page.limit, f.page.offset
    );
    let mut page_q = sqlx::query(&page_sql);
    if let Some(h) = &f.handle {
        count_q = count_q.bind(h);
        page_q = page_q.bind(h);
    }
    let count = count_q.fetch_one(db).await?;
    let rows = page_q.fetch_all(db).await?;

    if f.products {
        let ids: Vec<String> = rows.iter().map(|r| r.get("id")).collect();
        let linked: bool = sqlx::query_scalar(
            "select exists(select 1 from product where collection_id = any($1))",
        )
        .bind(&ids)
        .fetch_one(db)
        .await?;
        if linked {
            return Ok(None);
        }
    }
    let collections: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut c = collection(r);
            if f.products {
                c.insert("products".into(), Value::Array(vec![]));
            }
            Value::Object(c)
        })
        .collect();
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({
            "collections": collections,
            "count": count,
            "offset": f.page.offset,
            "limit": f.page.limit,
        }),
    )))
}

async fn one(db: &sqlx::PgPool, id: String) -> Result<Option<Response>, sqlx::Error> {
    let row = sqlx::query(&format!("{SELECT} where deleted_at is null and id = $1"))
        .bind(&id)
        .fetch_optional(db)
        .await?;
    Ok(Some(match row {
        Some(r) => medusa_http::json(StatusCode::OK, &json!({ "collection": collection(&r) })),
        None => medusa_http::not_found(format!("Collection with id: {id} was not found")),
    }))
}

fn collection(r: &PgRow) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".into(), r.get::<String, _>("id").into());
    m.insert("title".into(), r.get::<String, _>("title").into());
    m.insert("handle".into(), r.get::<String, _>("handle").into());
    m.insert("external_id".into(), opt_str(r, "external_id"));
    m.insert("created_at".into(), ts(r, "created_at"));
    m.insert("updated_at".into(), ts(r, "updated_at"));
    m
}

#[cfg(test)]
mod tests {
    use super::parse_list;

    #[test]
    fn storefront_queries() {
        let f = parse_list(Some("limit=100&offset=0")).unwrap();
        assert_eq!(f.page.limit, 100);
        let f = parse_list(Some("handle=verano&fields=%2Aproducts")).unwrap();
        assert!(f.products && f.handle.as_deref() == Some("verano"));
        for q in [
            "q=x",
            "order=title",
            "fields=*products.variants",
            "id=pcol_1",
            "handle=",
        ] {
            assert!(parse_list(Some(q)).is_none(), "{q}");
        }
    }
}
