//! `POST /admin/product-categories/:id/products`, as Medusa 2.23 answers it
//! (`@medusajs/medusa/dist/api/admin/product-categories/[id]/products/route.js`,
//! `batchLinkProductsToCategoryWorkflow` of `@medusajs/core-flows/product`). Notes:
//! `rust/research/catalog-small.md`.
//!
//! The step lists the products named in `add` and `remove` (live ones, with their live
//! categories) and hands each to the product module's `upsertProducts` with its whole
//! `category_ids`: the category's id appended for a product to add, taken out for one in
//! `remove` (a product in both is removed). The product module rewrites the product's rows of
//! `product_category_product` to that list; the product row itself is not written (its
//! `updated_at` stays) and no module event is published. Then the workflow publishes
//! `product.updated` with `{ id }` for every distinct id named, `add` first, live or not (an
//! unknown product id gets its event too). The answer is `refetchEntity` on the category with the
//! request's `fields`, as `GET /admin/product-categories/:id` reads it.
//!
//! Answered here: a body with only `add` and `remove` (lists of ids), a live category, products to
//! add that are not in it yet, and products whose rows point only to live categories (the module
//! keeps only the categories it reads, so a row to a deleted one would be dropped: not checked
//! against Medusa). Left to Medusa: a category that is not live (Medusa does not check it), a
//! product to add that is in the category already, the `fields` the category read leaves to
//! Medusa, any other query key, a cookie or a credential other than an admin bearer token, and
//! every body the validator refuses.

use super::catalog_writes::{Published, object_body, prelude, string};
use super::category_writes::{answer, answer_node};
use crate::store::is_id;
use crate::{Shared, auth_routes};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::request::Parts,
    response::Response,
};
use serde_json::{Map, Value};

type Answer = Result<Option<Response>, sqlx::Error>;

pub async fn category_products(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(state, req, "category products", |s, p, b| async move {
        link(&s, &p, &b, &id).await
    })
    .await
}

/// `createLinkBody()`: `add` and `remove`, each an optional list of strings (ids here).
fn link_body(body: &Map<String, Value>) -> Option<(Vec<String>, Vec<String>)> {
    let mut add = Vec::new();
    let mut remove = Vec::new();
    for (k, v) in body {
        let list = match k.as_str() {
            "add" => &mut add,
            "remove" => &mut remove,
            _ => return None,
        };
        for id in v.as_array()? {
            let id = string(id)?;
            if !is_id(&id) {
                return None;
            }
            list.push(id);
        }
    }
    Some((add, remove))
}

async fn link(state: &Shared, parts: &Parts, body: &[u8], category: &str) -> Answer {
    if !is_id(category) {
        return Ok(None);
    }
    let Some((add, remove)) = object_body(parts, body).and_then(|b| link_body(&b)) else {
        return Ok(None);
    };
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = answer_node(parts) else {
        return Ok(None);
    };
    // `[...new Set([...add, ...remove])]`: the ids of the events, in order.
    let mut named: Vec<String> = Vec::new();
    for id in add.iter().chain(&remove) {
        if !named.contains(id) {
            named.push(id.clone());
        }
    }

    let mut tx = state.db.begin().await?;
    let live: bool = sqlx::query_scalar(
        "select exists(select 1 from product_category where id = $1 and deleted_at is null)",
    )
    .bind(category)
    .fetch_one(&mut *tx)
    .await?;
    if !live && !named.is_empty() {
        // Medusa does not check the category: with no live product named, the step writes
        // nothing, the events go out and the read answers `{}`. A live product would get a row
        // to a category that is not live: left to Medusa.
        let any: bool = sqlx::query_scalar(
            "select exists(select 1 from product where id = any($1) and deleted_at is null)",
        )
        .bind(&named)
        .fetch_one(&mut *tx)
        .await?;
        if any {
            return Ok(None);
        }
    }
    // The live products named, locked, with the categories their rows point to and whether each
    // of those is live.
    let rows: Vec<(String, Option<String>, Option<bool>)> = sqlx::query_as(
        "select p.id, pc.product_category_id, c.id is not null and c.deleted_at is null \
         from product p \
         left join product_category_product pc on pc.product_id = p.id \
         left join product_category c on c.id = pc.product_category_id \
         where p.id = any($1) and p.deleted_at is null for update of p",
    )
    .bind(&named)
    .fetch_all(&mut *tx)
    .await?;
    let mut inserts = Vec::new();
    let mut deletes = Vec::new();
    let mut products: Vec<&str> = rows.iter().map(|(p, ..)| p.as_str()).collect();
    products.sort_unstable();
    products.dedup();
    for product in products {
        let mine: Vec<&(String, Option<String>, Option<bool>)> =
            rows.iter().filter(|(p, ..)| p == product).collect();
        if mine
            .iter()
            .any(|(_, c, live)| c.is_some() && *live != Some(true))
        {
            return Ok(None);
        }
        let holds = mine.iter().any(|(_, c, _)| c.as_deref() == Some(category));
        if remove.iter().any(|r| r == product) {
            if holds {
                deletes.push(product.to_owned());
            }
        } else if !holds {
            // One it holds already keeps its rows as they are (the module's collection dedupes).
            inserts.push(product.to_owned());
        }
    }
    if !inserts.is_empty() {
        sqlx::query(
            "insert into product_category_product (product_id, product_category_id) \
             select unnest($1::text[]), $2",
        )
        .bind(&inserts)
        .bind(category)
        .execute(&mut *tx)
        .await?;
    }
    if !deletes.is_empty() {
        sqlx::query(
            "delete from product_category_product where product_id = any($1) \
             and product_category_id = $2",
        )
        .bind(&deletes)
        .bind(category)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let mut published = Published::new();
    for id in &named {
        published.workflow("product.updated", id);
    }
    published.emit(events, "category products").await;
    answer(state, category, &node).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bodies_as_the_validator_takes_them() {
        let b = |v: Value| link_body(v.as_object().unwrap());
        assert_eq!(
            b(json!({"add": ["prod_1"], "remove": []})),
            Some((vec!["prod_1".to_owned()], vec![]))
        );
        assert_eq!(b(json!({})), Some((vec![], vec![])));
        assert!(b(json!({"add": null})).is_none());
        assert!(b(json!({"add": [1]})).is_none());
        assert!(b(json!({"add": ["a b"]})).is_none());
        assert!(b(json!({"other": []})).is_none());
    }
}
