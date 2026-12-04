//! `GET /store/currencies` and `GET /store/currencies/:code`, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/store/currencies`), with any `fields` the route allows:
//! currencies not deleted, ordered by `code`; on the retrieve the code is matched in lower case
//! (`PEN` finds `pen`). `rounding` is a JavaScript number in the answer (`0`, `0.05`).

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
        let node = take_fields(&mut q, "store/currencies#listTransformQueryConfig");
        q.is_empty().then_some((page, node))
    });
    let answer = match parsed {
        Some((page, node)) if answerable(&state, req.headers()).await => {
            list_page(&state.db, page, &node).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "currencies", answer).await
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(code): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, "store/currencies#retrieveTransformQueryConfig");
        q.is_empty().then_some(node)
    });
    // A non-ASCII code goes to Medusa rather than trust Rust and JavaScript to lower-case it
    // the same way.
    let answer = match node {
        Some(node) if code.is_ascii() && answerable(&state, req.headers()).await => {
            one(&state.db, code, &node).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "currency", answer).await
}

async fn list_page(
    db: &sqlx::PgPool,
    page: Page,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let codes_sql = format!(
        "select code from currency where deleted_at is null order by code asc limit {} offset {}",
        page.limit, page.offset
    );
    let codes = sqlx::query_scalar::<_, String>(&codes_sql).fetch_all(db);
    let count =
        sqlx::query_scalar::<_, i64>("select count(*) from currency where deleted_at is null")
            .fetch_one(db);
    let (codes, count) = tokio::try_join!(codes, count)?;
    let Some(currencies) = Graph::new(db, "currency")
        .fetch("Currency", &codes, node)
        .await?
    else {
        return Ok(None);
    };
    Ok(reply(
        StatusCode::OK,
        json!({ "currencies": currencies, "count": count, "offset": page.offset, "limit": page.limit }),
    ))
}

async fn one(
    db: &sqlx::PgPool,
    code: String,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let found: Option<String> =
        sqlx::query_scalar("select code from currency where deleted_at is null and code = $1")
            .bind(code.to_ascii_lowercase())
            .fetch_optional(db)
            .await?;
    let Some(found) = found else {
        return Ok(Some(medusa_http::not_found(format!(
            "Currency with code: {code} was not found"
        ))));
    };
    let Some(mut currencies) = Graph::new(db, "currency")
        .fetch("Currency", &[found], node)
        .await?
    else {
        return Ok(None);
    };
    Ok(currencies
        .pop()
        .and_then(|currency| reply(StatusCode::OK, json!({ "currency": currency }))))
}
