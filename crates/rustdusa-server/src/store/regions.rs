//! `GET /store/regions` and `GET /store/regions/:id`, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/store/regions`).
//!
//! Read from Medusa's SQL log: regions not deleted, ordered by `id`; countries loaded in a second
//! query with **no ORDER BY**, so in the table's physical order (the same query is run here).
//! Only `limit` and `offset` are taken on the list and nothing on the retrieve; filters, `fields`
//! and `q` go to Medusa.

use super::{Page, answerable, json_col, opt_ts, or_forward, plain_query, take_page, ts};
use crate::{Shared, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Row, postgres::PgRow};

const DEFAULT_LIMIT: i64 = 50;

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let page = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, DEFAULT_LIMIT)?;
        q.is_empty().then_some(page)
    });
    let answer = match page {
        Some(page) if answerable(&state, req.headers()).await => list_page(&state.db, page).await,
        _ => Ok(None),
    };
    or_forward(&state, req, "regions", answer).await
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
    or_forward(&state, req, "region", answer).await
}

async fn list_page(db: &sqlx::PgPool, page: Page) -> Result<Option<Response>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "{REGION_SELECT} where deleted_at is null order by id asc limit {} offset {}",
        page.limit, page.offset
    ))
    .fetch_all(db)
    .await?;
    let count: i64 = sqlx::query_scalar("select count(*) from region where deleted_at is null")
        .fetch_one(db)
        .await?;
    let regions = with_countries(db, &rows).await?;
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "regions": regions, "count": count, "offset": page.offset, "limit": page.limit }),
    )))
}

async fn one(db: &sqlx::PgPool, id: String) -> Result<Option<Response>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "{REGION_SELECT} where deleted_at is null and id = $1"
    ))
    .bind(&id)
    .fetch_all(db)
    .await?;
    let res = match with_countries(db, &rows).await?.pop() {
        Some(region) => medusa_http::json(StatusCode::OK, &json!({ "region": region })),
        None => medusa_http::not_found(format!("Region with id: {id} was not found")),
    };
    Ok(Some(res))
}

const REGION_SELECT: &str =
    "select id, name, currency_code, created_at, updated_at, deleted_at, metadata from region";

async fn with_countries(db: &sqlx::PgPool, rows: &[PgRow]) -> Result<Vec<Value>, sqlx::Error> {
    let ids: Vec<String> = rows.iter().map(|r| r.get("id")).collect();
    let countries = sqlx::query(
        "select iso_2, iso_3, num_code, name, display_name, region_id, metadata, created_at, \
         updated_at, deleted_at from region_country where deleted_at is null and region_id = any($1)",
    )
    .bind(&ids)
    .fetch_all(db)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let id: String = r.get("id");
            let mine: Vec<Value> = countries
                .iter()
                .filter(|c| c.get::<Option<String>, _>("region_id").as_deref() == Some(&id))
                .map(country)
                .collect();
            let mut m = Map::new();
            m.insert("id".into(), id.into());
            m.insert("name".into(), r.get::<String, _>("name").into());
            m.insert(
                "currency_code".into(),
                r.get::<String, _>("currency_code").into(),
            );
            m.insert("created_at".into(), ts(r, "created_at"));
            m.insert("updated_at".into(), ts(r, "updated_at"));
            m.insert("deleted_at".into(), opt_ts(r, "deleted_at"));
            m.insert("metadata".into(), json_col(r, "metadata"));
            m.insert("countries".into(), Value::Array(mine));
            Value::Object(m)
        })
        .collect())
}

/// A country as `c0.*` returns it: every column, in table order.
fn country(c: &PgRow) -> Value {
    let mut m = Map::new();
    for col in [
        "iso_2",
        "iso_3",
        "num_code",
        "name",
        "display_name",
        "region_id",
    ] {
        m.insert(col.into(), c.get::<Option<String>, _>(col).into());
    }
    m.insert("metadata".into(), json_col(c, "metadata"));
    m.insert("created_at".into(), ts(c, "created_at"));
    m.insert("updated_at".into(), ts(c, "updated_at"));
    m.insert("deleted_at".into(), opt_ts(c, "deleted_at"));
    Value::Object(m)
}
