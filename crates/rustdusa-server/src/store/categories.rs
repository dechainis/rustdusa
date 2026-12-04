//! `GET /store/product-categories` and `GET /store/product-categories/:id`, as Medusa 2.23 answers
//! them (`@medusajs/medusa/dist/api/store/product-categories`).
//!
//! What Medusa does, read from its SQL log and kept here on purpose:
//! - only active, non-internal categories, ordered by `id`, then `rank`;
//! - the parent is joined with no `is_active`/`is_internal` filter;
//! - children are loaded in a second query with **no ORDER BY** and no `is_active`/`is_internal`
//!   filter, so they come in the table's physical order: the same query is run here for the same
//!   order;
//! - a retrieve by an unknown id answers `200 {}` (the route checks `if (!category)` on an array).
//!
//! Requests are answered here only when every part is understood; anything else is forwarded.

use super::{digits, plain_query, valid_publishable_key};
use crate::{Shared, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Row, postgres::PgRow};
use std::collections::HashMap;

/// `fields` values answered here: none (Medusa's defaults) and the storefront's. Both produce the
/// same body as long as no category has a grandparent, which [`fetch`] checks.
const ACCEPTED_FIELDS: [&str; 2] = [
    "*category_children, *parent_category, *parent_category.parent_category",
    "*category_children,*parent_category,*parent_category.parent_category",
];
const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 1000;

enum Parent {
    Any,
    Root,
    Id(String),
}

struct Filter {
    id: Option<String>,
    handle: Option<String>,
    parent: Parent,
    limit: i64,
    offset: i64,
}

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let filter = parse_list(req.uri().query());
    match (state.ported, filter) {
        (true, Some(filter))
            if !medusa_http::needs_medusa(req.headers())
                && valid_publishable_key(&state.db, req.headers()).await =>
        {
            match fetch(&state.db, &filter).await {
                Ok(Some((cats, count))) => medusa_http::json(
                    StatusCode::OK,
                    &json!({
                        "product_categories": cats,
                        "count": count,
                        "offset": filter.offset,
                        "limit": filter.limit,
                    }),
                ),
                Ok(None) => state.upstream.forward(req).await,
                Err(err) => {
                    eprintln!("rustdusa: categories: {err}");
                    state.upstream.forward(req).await
                }
            }
        }
        _ => state.upstream.forward(req).await,
    }
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let accepted = plain_query(req.uri().query()).is_some_and(|q| {
        q.iter()
            .all(|(k, v)| k == "fields" && ACCEPTED_FIELDS.contains(&v.as_str()))
    });
    if !(state.ported
        && accepted
        && !medusa_http::needs_medusa(req.headers())
        && valid_publishable_key(&state.db, req.headers()).await)
    {
        return state.upstream.forward(req).await;
    }
    let filter = Filter {
        id: Some(id),
        handle: None,
        parent: Parent::Any,
        limit: 1,
        offset: 0,
    };
    match fetch(&state.db, &filter).await {
        Ok(Some((mut cats, _))) => {
            let body = match cats.pop() {
                Some(cat) => json!({ "product_category": cat }),
                None => json!({}),
            };
            medusa_http::json(StatusCode::OK, &body)
        }
        Ok(None) => state.upstream.forward(req).await,
        Err(err) => {
            eprintln!("rustdusa: category: {err}");
            state.upstream.forward(req).await
        }
    }
}

fn parse_list(raw: Option<&str>) -> Option<Filter> {
    let q: HashMap<String, String> = plain_query(raw)?;
    let mut filter = Filter {
        id: None,
        handle: None,
        parent: Parent::Any,
        limit: DEFAULT_LIMIT,
        offset: 0,
    };
    for (k, v) in q {
        match k.as_str() {
            "fields" if ACCEPTED_FIELDS.contains(&v.as_str()) => {}
            "limit" => filter.limit = digits(&v).filter(|n| (1..=MAX_LIMIT).contains(n))?,
            "offset" => filter.offset = digits(&v)?,
            "handle" if !v.is_empty() => filter.handle = Some(v),
            "parent_category_id" if v == "null" => filter.parent = Parent::Root,
            "parent_category_id" if v.starts_with("pcat_") => filter.parent = Parent::Id(v),
            _ => return None,
        }
    }
    Some(filter)
}

const CATEGORY_COLUMNS: &str = "id, name, description, handle, mpath, is_active, is_internal, rank, \
     external_id, metadata, parent_category_id, created_at, updated_at, deleted_at";

/// The page of categories and the total count, or `None` when the data holds a case this port has
/// not been checked against (a category whose parent has a parent, or whose parent is missing).
async fn fetch(db: &sqlx::PgPool, f: &Filter) -> Result<Option<(Vec<Value>, i64)>, sqlx::Error> {
    let mut wh =
        String::from("p0.deleted_at is null and p0.is_active = true and p0.is_internal = false");
    let mut binds: Vec<String> = Vec::new();
    if let Some(id) = &f.id {
        binds.push(id.clone());
        wh.push_str(&format!(" and p0.id = ${}", binds.len()));
    }
    if let Some(h) = &f.handle {
        binds.push(h.clone());
        wh.push_str(&format!(" and p0.handle = ${}", binds.len()));
    }
    match &f.parent {
        Parent::Any => {}
        Parent::Root => wh.push_str(" and p0.parent_category_id is null"),
        Parent::Id(p) => {
            binds.push(p.clone());
            wh.push_str(&format!(" and p0.parent_category_id = ${}", binds.len()));
        }
    }
    let joins = "from product_category p0 \
         left join product_category p1 on p0.parent_category_id = p1.id and p1.deleted_at is null";

    let count_sql = format!("select count(*) {joins} where {wh}");
    let mut count_q = sqlx::query_scalar::<_, i64>(&count_sql);
    for b in &binds {
        count_q = count_q.bind(b);
    }
    let count = count_q.fetch_one(db).await?;

    let page_sql = format!(
        "select p0.id, p0.name, p0.description, p0.handle, p0.rank, p0.external_id, \
         p0.parent_category_id, p0.created_at, p0.updated_at, p0.metadata, \
         p1.id as p1_id, p1.name as p1_name, p1.description as p1_description, \
         p1.handle as p1_handle, p1.mpath as p1_mpath, p1.is_active as p1_is_active, \
         p1.is_internal as p1_is_internal, p1.rank as p1_rank, p1.external_id as p1_external_id, \
         p1.metadata as p1_metadata, p1.parent_category_id as p1_parent_category_id, \
         p1.created_at as p1_created_at, p1.updated_at as p1_updated_at, \
         p1.deleted_at as p1_deleted_at \
         {joins} where {wh} order by p0.id asc, p0.rank asc limit {} offset {}",
        f.limit, f.offset
    );
    let mut page_q = sqlx::query(&page_sql);
    for b in &binds {
        page_q = page_q.bind(b);
    }
    let rows = page_q.fetch_all(db).await?;

    let ids: Vec<String> = rows.iter().map(|r| r.get("id")).collect();
    let child_sql = format!(
        "select {CATEGORY_COLUMNS} from product_category \
         where deleted_at is null and parent_category_id = any($1)"
    );
    let children = sqlx::query(&child_sql).bind(&ids).fetch_all(db).await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let parent_id: Option<String> = r.get("parent_category_id");
        let p1_id: Option<String> = r.get("p1_id");
        let parent = match (&parent_id, p1_id) {
            (None, _) => Value::Null,
            (Some(_), None) => return Ok(None),
            (Some(_), Some(_)) => {
                if r.get::<Option<String>, _>("p1_parent_category_id")
                    .is_some()
                {
                    return Ok(None);
                }
                category_full(r, "p1_")
            }
        };
        let id: String = r.get("id");
        let kids: Vec<Value> = children
            .iter()
            .filter(|c| c.get::<Option<String>, _>("parent_category_id").as_deref() == Some(&id))
            .map(|c| category_full(c, ""))
            .collect();

        let mut m = Map::new();
        m.insert("id".into(), Value::String(id.clone()));
        m.insert("name".into(), r.get::<String, _>("name").into());
        m.insert(
            "description".into(),
            r.get::<String, _>("description").into(),
        );
        m.insert("handle".into(), r.get::<String, _>("handle").into());
        m.insert("rank".into(), r.get::<i32, _>("rank").into());
        m.insert("external_id".into(), opt_str(r, "external_id"));
        m.insert("parent_category_id".into(), parent_id.into());
        m.insert("created_at".into(), ts(r, "created_at"));
        m.insert("updated_at".into(), ts(r, "updated_at"));
        m.insert(
            "metadata".into(),
            r.get::<Option<Value>, _>("metadata").into(),
        );
        m.insert("parent_category".into(), parent);
        m.insert("category_children".into(), Value::Array(kids));
        out.push(Value::Object(m));
    }
    Ok(Some((out, count)))
}

/// A category with every column, as Medusa nests a parent or a child (`*parent_category`).
fn category_full(r: &PgRow, p: &str) -> Value {
    let c = |name: &str| format!("{p}{name}");
    let mut m = Map::new();
    m.insert("id".into(), r.get::<String, _>(c("id").as_str()).into());
    m.insert("name".into(), r.get::<String, _>(c("name").as_str()).into());
    m.insert(
        "description".into(),
        r.get::<String, _>(c("description").as_str()).into(),
    );
    m.insert(
        "handle".into(),
        r.get::<String, _>(c("handle").as_str()).into(),
    );
    m.insert(
        "mpath".into(),
        r.get::<String, _>(c("mpath").as_str()).into(),
    );
    m.insert(
        "is_active".into(),
        r.get::<bool, _>(c("is_active").as_str()).into(),
    );
    m.insert(
        "is_internal".into(),
        r.get::<bool, _>(c("is_internal").as_str()).into(),
    );
    m.insert("rank".into(), r.get::<i32, _>(c("rank").as_str()).into());
    m.insert("external_id".into(), opt_str(r, &c("external_id")));
    m.insert(
        "metadata".into(),
        r.get::<Option<Value>, _>(c("metadata").as_str()).into(),
    );
    m.insert(
        "parent_category_id".into(),
        opt_str(r, &c("parent_category_id")),
    );
    m.insert("created_at".into(), ts(r, &c("created_at")));
    m.insert("updated_at".into(), ts(r, &c("updated_at")));
    m.insert("deleted_at".into(), opt_ts(r, &c("deleted_at")));
    Value::Object(m)
}

fn opt_str(r: &PgRow, col: &str) -> Value {
    r.get::<Option<String>, _>(col).into()
}

fn ts(r: &PgRow, col: &str) -> Value {
    medusa_http::iso(r.get(col)).into()
}

fn opt_ts(r: &PgRow, col: &str) -> Value {
    r.get::<Option<chrono::DateTime<chrono::Utc>>, _>(col)
        .map(medusa_http::iso)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storefront_query_is_answered_here() {
        let f = parse_list(Some(
            "fields=%2Acategory_children%2C+%2Aparent_category%2C+%2Aparent_category.parent_category&limit=100",
        ))
        .unwrap();
        assert_eq!(f.limit, 100);
    }

    #[test]
    fn anything_unknown_goes_to_medusa() {
        for q in [
            "q=x",
            "order=name",
            "limit=abc",
            "limit=0",
            "locale=es",
            "fields=*products",
            "handle[]=a",
        ] {
            assert!(parse_list(Some(q)).is_none(), "{q}");
        }
    }
}
