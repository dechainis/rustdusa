//! `GET /admin/product-categories` and `/:id` (`refetchEntities`, `product_category`), with any
//! `fields` over the category, its parent and its children.
//!
//! As the Store API's ([`crate::store::categories`]) but with no default filter: inactive and
//! internal categories are listed too. Ordered by `id`, then `rank` (the product module's
//! category repository), `limit` 50. A retrieve by an unknown id answers `404 Product category
//! with id: <id> was not found` (the admin route checks the first row; the Store API's checks the
//! array and answers `200 {}`).
//!
//! The list takes `is_active` and `is_internal` (`"true"` or `"false"`, `booleanString()`) and one
//! `handle`, joined with `and` as the ORM does.
//!
//! The same requests are left to Medusa as in the Store API: deeper relations and `products`.
//! `fields` that replace the defaults and ask for both the parent and the children in full make
//! the read write the page's `updated_at`, as in the Store API ([`writes_on_read`]): written here
//! too, then read. Filters, `q`, `order` and the ancestor and descendant trees go to Medusa.

use super::{answerable, page_reply};
use crate::store::categories::{known, touch, writes_on_read};
use crate::store::{Page, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, fields::Node, graph::Graph, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Value, json};

const DEFAULT_LIMIT: i64 = 50;
const LIST_CONFIG: &str = "admin/product-categories#listProductCategoryConfig";
pub(super) const RETRIEVE_CONFIG: &str = "admin/product-categories#retrieveProductCategoryConfig";

/// The list's filters on the category's own columns.
#[derive(Default)]
pub(super) struct Filters {
    handle: Option<String>,
    is_active: Option<bool>,
    is_internal: Option<bool>,
}

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, DEFAULT_LIMIT)?;
        let node = take_fields(&mut q, LIST_CONFIG);
        let mut filters = Filters::default();
        for (k, v) in q {
            let flag = match v.as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            };
            match k.as_str() {
                "is_active" => filters.is_active = Some(flag?),
                "is_internal" => filters.is_internal = Some(flag?),
                "handle" if !v.is_empty() => filters.handle = Some(v),
                _ => return None,
            }
        }
        known(&node).then_some((page, node, filters))
    });
    let answer = match parsed {
        Some((page, node, filters)) if answerable(&state, req.headers()) => {
            let writes = writes_on_read(&node, LIST_CONFIG);
            fetch(&state.db, None, &filters, &page, &node, writes)
                .await
                .map(|found| {
                    found.and_then(|(cats, count)| {
                        page_reply("product_categories", cats, count, page.offset, page.limit)
                    })
                })
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin categories", answer).await
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, RETRIEVE_CONFIG);
        (q.is_empty() && known(&node)).then_some(node)
    });
    let answer = match node {
        Some(node) if answerable(&state, req.headers()) => {
            let page = Page {
                limit: 1,
                offset: 0,
            };
            let writes = writes_on_read(&node, RETRIEVE_CONFIG);
            fetch(
                &state.db,
                Some(&id),
                &Filters::default(),
                &page,
                &node,
                writes,
            )
            .await
            .map(|found| {
                found.and_then(|(mut cats, _)| match cats.pop() {
                    Some(cat) => reply(StatusCode::OK, json!({ "product_category": cat })),
                    None => Some(medusa_http::not_found(format!(
                        "Product category with id: {id} was not found"
                    ))),
                })
            })
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin category", answer).await
}

/// The page of categories and the total count, or `None` when the reader declines. `writes`:
/// the read writes the page's `updated_at` first ([`writes_on_read`]).
pub(super) async fn fetch(
    db: &sqlx::PgPool,
    id: Option<&str>,
    filters: &Filters,
    page: &Page,
    node: &Node,
    writes: bool,
) -> Result<Option<(Vec<Value>, i64)>, sqlx::Error> {
    let mut wh = String::from(if id.is_some() {
        "deleted_at is null and id = $1"
    } else {
        "deleted_at is null and $1::text is null"
    });
    wh.push_str(" and ($2::text is null or handle = $2)");
    wh.push_str(" and ($3::bool is null or is_active = $3)");
    wh.push_str(" and ($4::bool is null or is_internal = $4)");
    let count_sql = format!("select count(*) from product_category where {wh}");
    let ids_sql = format!(
        "select id from product_category where {wh} order by id asc, rank asc limit {} offset {}",
        page.limit, page.offset
    );
    let (count, ids) = tokio::try_join!(
        sqlx::query_scalar::<_, i64>(&count_sql)
            .bind(id)
            .bind(&filters.handle)
            .bind(filters.is_active)
            .bind(filters.is_internal)
            .fetch_one(db),
        sqlx::query_scalar::<_, String>(&ids_sql)
            .bind(id)
            .bind(&filters.handle)
            .bind(filters.is_active)
            .bind(filters.is_internal)
            .fetch_all(db)
    )?;
    if writes {
        touch(db, &ids).await?;
    }
    let cats = Graph::new(db, "product")
        .fetch("ProductCategory", &ids, node)
        .await?;
    Ok(cats.map(|cats| (cats, count)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{fields, model};

    #[test]
    fn the_read_that_writes() {
        let config = model::route(LIST_CONFIG);
        let defaults = fields::tree(&fields::select(None, config));
        assert!(known(&defaults) && !writes_on_read(&defaults, LIST_CONFIG));
        let partial = fields::tree(&fields::select(
            Some("name,*parent_category,*category_children"),
            config,
        ));
        assert!(known(&partial) && writes_on_read(&partial, LIST_CONFIG));
        let products = fields::tree(&fields::select(Some("*products"), config));
        assert!(!known(&products));
    }
}
