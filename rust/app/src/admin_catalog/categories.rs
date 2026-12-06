//! `GET /admin/product-categories` and `/:id` (`refetchEntities`, `product_category`), with any
//! `fields` over the category, its parent and its children.
//!
//! As the Store API's ([`crate::store::categories`]) but with no default filter: inactive and
//! internal categories are listed too. Ordered by `id`, then `rank` (the product module's
//! category repository), `limit` 50. A retrieve by an unknown id answers `404 Product category
//! with id: <id> was not found` (the admin route checks the first row; the Store API's checks the
//! array and answers `200 {}`).
//!
//! The same requests are left to Medusa as in the Store API: deeper relations, `products`, and
//! `fields` that replace the defaults and ask for both the parent and the children in full (that
//! read writes every category's `updated_at`). Filters, `q`, `order` and the ancestor and
//! descendant trees go to Medusa too.

use super::{answerable, page_reply};
use crate::store::categories::checked;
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

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, DEFAULT_LIMIT)?;
        let node = take_fields(&mut q, LIST_CONFIG);
        (q.is_empty() && checked(&node, LIST_CONFIG)).then_some((page, node))
    });
    let answer = match parsed {
        Some((page, node)) if answerable(&state, req.headers()) => {
            fetch(&state.db, None, &page, &node).await.map(|found| {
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
        (q.is_empty() && checked(&node, RETRIEVE_CONFIG)).then_some(node)
    });
    let answer = match node {
        Some(node) if answerable(&state, req.headers()) => {
            let page = Page {
                limit: 1,
                offset: 0,
            };
            fetch(&state.db, Some(&id), &page, &node)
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

/// The page of categories and the total count, or `None` when the reader declines.
pub(super) async fn fetch(
    db: &sqlx::PgPool,
    id: Option<&str>,
    page: &Page,
    node: &Node,
) -> Result<Option<(Vec<Value>, i64)>, sqlx::Error> {
    let wh = if id.is_some() {
        "deleted_at is null and id = $1"
    } else {
        "deleted_at is null and $1::text is null"
    };
    let count_sql = format!("select count(*) from product_category where {wh}");
    let ids_sql = format!(
        "select id from product_category where {wh} order by id asc, rank asc limit {} offset {}",
        page.limit, page.offset
    );
    let (count, ids) = tokio::try_join!(
        sqlx::query_scalar::<_, i64>(&count_sql)
            .bind(id)
            .fetch_one(db),
        sqlx::query_scalar::<_, String>(&ids_sql)
            .bind(id)
            .fetch_all(db)
    )?;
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
    fn the_write_on_read_goes_to_medusa() {
        let config = model::route(LIST_CONFIG);
        let defaults = fields::tree(&fields::select(None, config));
        assert!(checked(&defaults, LIST_CONFIG), "the defaults are answered");
        let partial = fields::tree(&fields::select(
            Some("name,*parent_category,*category_children"),
            config,
        ));
        assert!(!checked(&partial, LIST_CONFIG));
        let products = fields::tree(&fields::select(Some("*products"), config));
        assert!(!checked(&products, LIST_CONFIG));
    }
}
