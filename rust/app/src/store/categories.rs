//! `GET /store/product-categories` and `GET /store/product-categories/:id`, as Medusa 2.23 answers
//! them (`@medusajs/medusa/dist/api/store/product-categories`), with any `fields` over the
//! category, its parent and its children.
//!
//! What Medusa does, read from its SQL log and kept here on purpose:
//! - only active, non-internal categories, ordered by `id`, then `rank`; the parent and the
//!   children are read with no such filter (by the generic reader, [`crate::graph`]);
//! - a parent's own parent is never written, even when `fields` asks for it;
//! - a retrieve by an unknown id answers `200 {}` (the route checks `if (!category)` on an array).
//!
//! - a read whose `fields` replace the defaults (the category is loaded partially) and ask for
//!   both the parent and the children in full **writes**: the ORM's flush while it loads the
//!   relations runs `update product_category set parent_category_id = <the same>, updated_at =
//!   <now>` on every category of the page (not on parents or children outside it), and the answer
//!   carries the new `updated_at`. No event. Reproduced here: the page's rows are written, then
//!   read ([`writes_on_read`]).
//!
//! The list takes `limit`, `offset`, one `handle` and `parent_category_id` (`null` for the roots
//! or one id). `q`, `order`, the ancestor and descendant trees, `products` and deeper relations
//! go to Medusa.

use super::{Page, answerable, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, fields::Node, graph::Graph, model};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Value, json};

const DEFAULT_LIMIT: i64 = 50;
const LIST_CONFIG: &str = "store/product-categories#listProductCategoryConfig";
const RETRIEVE_CONFIG: &str = "store/product-categories#retrieveProductCategoryConfig";

enum Parent {
    Any,
    Root,
    Id(String),
}

struct Filter {
    id: Option<String>,
    handle: Option<String>,
    parent: Parent,
    page: Page,
    node: Node,
    /// The read writes the page's `updated_at` ([`writes_on_read`]).
    writes: bool,
}

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let answer = match parse_list(req.uri().query()) {
        Some(filter) if answerable(&state, req.headers()).await => {
            fetch(&state.db, &filter).await.map(|found| {
                found.and_then(|(cats, count)| {
                    reply(
                        StatusCode::OK,
                        json!({
                            "product_categories": cats,
                            "count": count,
                            "offset": filter.page.offset,
                            "limit": filter.page.limit,
                        }),
                    )
                })
            })
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "categories", answer).await
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(
            &mut q,
            "store/product-categories#retrieveProductCategoryConfig",
        );
        (q.is_empty() && known(&node)).then_some(node)
    });
    let answer = match node {
        Some(node) if answerable(&state, req.headers()).await => {
            let filter = Filter {
                id: Some(id),
                handle: None,
                parent: Parent::Any,
                page: Page {
                    limit: 1,
                    offset: 0,
                },
                writes: writes_on_read(&node, RETRIEVE_CONFIG),
                node,
            };
            fetch(&state.db, &filter).await.map(|found| {
                found.and_then(|(mut cats, _)| {
                    let body = match cats.pop() {
                        Some(cat) => json!({ "product_category": cat }),
                        None => json!({}),
                    };
                    reply(StatusCode::OK, body)
                })
            })
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "category", answer).await
}

fn parse_list(raw: Option<&str>) -> Option<Filter> {
    let mut q = plain_query(raw)?;
    let page = take_page(&mut q, DEFAULT_LIMIT)?;
    let node = take_fields(&mut q, LIST_CONFIG);
    let writes = writes_on_read(&node, LIST_CONFIG);
    let mut filter = Filter {
        id: None,
        handle: None,
        parent: Parent::Any,
        page,
        node,
        writes,
    };
    for (k, v) in q {
        match k.as_str() {
            "handle" if !v.is_empty() => filter.handle = Some(v),
            "parent_category_id" if v == "null" => filter.parent = Parent::Root,
            "parent_category_id" if v.starts_with("pcat_") => filter.parent = Parent::Id(v),
            _ => return None,
        }
    }
    known(&filter.node).then_some(filter)
}

/// The relations these routes were checked with: the parent (and its parent, which Medusa leaves
/// out) and the children.
pub(crate) fn known(node: &Node) -> bool {
    node.children
        .iter()
        .all(|(name, child)| match name.as_str() {
            "parent_category" => child
                .children
                .iter()
                .all(|(n, grandparent)| n == "parent_category" && grandparent.children.is_empty()),
            "category_children" => child.children.is_empty(),
            _ => false,
        })
        && !node.fields.iter().any(|f| f == "products")
}

/// Whether Medusa's read writes (checked on a plain Medusa, store and admin routes, list and
/// retrieve): `fields` replace the defaults, so the category is loaded partially, and ask for both
/// the parent and the children in full. The ORM then flushes the page's categories while it loads
/// the children: `parent_category_id` to the value it has, `updated_at` to now.
pub(crate) fn writes_on_read(node: &Node, config: &str) -> bool {
    let both_in_full = ["parent_category", "category_children"]
        .iter()
        .all(|r| node.child(r).is_some_and(Node::star));
    let partial = model::route(config)
        .defaults
        .iter()
        .filter(|d| !d.starts_with('*'))
        .any(|d| !node.fields.contains(d));
    both_in_full && partial
}

/// The routes that answer a category after writing it (a create, an update, a link) leave a read
/// that writes again to Medusa.
pub(crate) fn checked(node: &Node, config: &str) -> bool {
    known(node) && !writes_on_read(node, config)
}

/// The write of a read that writes: the page's categories get one `updated_at` (Medusa's ORM
/// sets each row's own, the same millisecond or the next), as JavaScript dates hold it.
pub(crate) async fn touch(db: &sqlx::PgPool, ids: &[String]) -> Result<(), sqlx::Error> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query("update product_category set updated_at = $2 where id = any($1)")
        .bind(ids)
        .bind(super::customer_writes::now())
        .execute(db)
        .await?;
    Ok(())
}

/// The page of categories and the total count, or `None` when the reader declines.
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
    let count_sql = format!("select count(*) from product_category p0 where {wh}");
    let ids_sql = format!(
        "select p0.id from product_category p0 where {wh} \
         order by p0.id asc, p0.rank asc limit {} offset {}",
        f.page.limit, f.page.offset
    );
    let mut count_q = sqlx::query_scalar::<_, i64>(&count_sql);
    let mut ids_q = sqlx::query_scalar::<_, String>(&ids_sql);
    for b in &binds {
        count_q = count_q.bind(b);
        ids_q = ids_q.bind(b);
    }
    let (count, ids) = tokio::try_join!(count_q.fetch_one(db), ids_q.fetch_all(db))?;
    if f.writes {
        touch(db, &ids).await?;
    }
    let cats = Graph::new(db, "product")
        .fetch("ProductCategory", &ids, &f.node)
        .await?;
    Ok(cats.map(|cats| (cats, count)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_read_that_writes() {
        let f = parse_list(Some("fields=name,*parent_category,*category_children")).unwrap();
        assert!(f.writes);
        let f = parse_list(Some("fields=*parent_category,*category_children")).unwrap();
        assert!(!f.writes, "the defaults are kept");
        let f = parse_list(Some("fields=name,*parent_category")).unwrap();
        assert!(!f.writes);
    }

    #[test]
    fn storefront_query_is_answered_here() {
        let f = parse_list(Some(
            "fields=%2Acategory_children%2C+%2Aparent_category%2C+%2Aparent_category.parent_category&limit=100",
        ))
        .unwrap();
        assert_eq!(f.page.limit, 100);
        assert!(
            f.node
                .child("parent_category")
                .unwrap()
                .child("parent_category")
                .is_some()
        );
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
            "fields=*category_children.category_children",
            "handle[]=a",
            "include_descendants_tree=true",
        ] {
            assert!(parse_list(Some(q)).is_none(), "{q}");
        }
    }
}
