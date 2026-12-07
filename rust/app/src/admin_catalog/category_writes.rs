//! Admin API writes of product categories, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/admin/product-categories`, `@medusajs/core-flows/product-category`
//! and the product module's category service and tree repository,
//! `@medusajs/product/dist/repositories/product-category.js`). See
//! `rust/research/admin-small-writes.md`.
//!
//! - `POST /admin/product-categories`: `createProductCategoriesWorkflow`. The handle is the one
//!   given or `kebabCase(name)` (`??=`: an empty handle stays empty); the rank is the one given or
//!   the number of live siblings, clamped to that number; `mpath` is the parent's `mpath` and the
//!   new id joined by a dot (the id alone for a root). Events: `product.product-category.created`,
//!   then the workflow's `product-category.created`.
//! - `POST /admin/product-categories/:id`: `updateProductCategoriesWorkflow` by selector, the
//!   repository's plain branch (no new parent, no rank): each named column is set (`metadata`
//!   replaced, not merged). `product.product-category.updated`, `product-category.updated`.
//! - `DELETE /admin/product-categories/:id`: the repository's soft delete: siblings ranked after
//!   it move up one (their `rank` and `updated_at`), then its `deleted_at` (and `updated_at`).
//!   `product.product-category.deleted`, `product-category.deleted`. Its rows in
//!   `product_category_product` stay.
//!
//! The answer of a create or update is `refetchEntities` on the id with the request's `fields`,
//! as [`super::categories`] reads it.
//!
//! Left to Medusa: a session cookie or any credential other than an admin bearer token; a query
//! other than `fields` (none at all on a delete), and the `fields` the admin read leaves to
//! Medusa; a body with any key or value not listed here (`additional_data`, non-strings, NUL, a
//! rank that is not a whole number); a create whose rank lands before the last sibling (the
//! siblings are reranked), a parent that is not live, a handle a live category has, a name that is
//! not plain ASCII when the handle comes from it; an update that names a rank or a new parent (the
//! tree is reordered), an empty handle, an update that changes nothing; an id that is not live; a
//! delete of a category with live children (Medusa's 400). This assumes the plain workflows: no
//! hook handlers (`categoriesCreated`...).

use super::catalog_writes::{
    Published, already_exists, kebab_case, nullable, object_body, prelude, string, validated,
};
use super::categories::{RETRIEVE_CONFIG, fetch};
use crate::store::categories::checked;
use crate::store::{Page, is_id, new_id, plain_query, reply, take_fields};
use crate::validation::schemas::{CATEGORY_CREATE, CATEGORY_UPDATE, Q_CATEGORY};
use crate::{Shared, auth_routes, fields::Node, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

type Answer = Result<Option<Response>, sqlx::Error>;

/// The columns of `CreateProductCategory` / `UpdateProductCategory` a body names.
#[derive(Default)]
struct Input {
    name: Option<String>,
    description: Option<String>,
    handle: Option<String>,
    is_internal: Option<bool>,
    is_active: Option<bool>,
    parent_category_id: Option<Option<String>>,
    external_id: Option<Option<String>>,
    metadata: Option<Option<Map<String, Value>>>,
    rank: Option<i32>,
}

/// The body as the strict validator takes it; `None` for anything else.
fn input(body: &Map<String, Value>) -> Option<Input> {
    let mut i = Input::default();
    for (k, v) in body {
        match k.as_str() {
            "name" => i.name = Some(string(v)?),
            "description" => i.description = Some(string(v)?),
            "handle" => i.handle = Some(string(v)?),
            "is_internal" => i.is_internal = Some(v.as_bool()?),
            "is_active" => i.is_active = Some(v.as_bool()?),
            "parent_category_id" => i.parent_category_id = Some(nullable(v)?),
            "external_id" => i.external_id = Some(nullable(v)?),
            "metadata" => {
                i.metadata = Some(match v {
                    Value::Null => None,
                    v => Some(crate::store::customer_writes::metadata(v)?),
                })
            }
            "rank" => {
                let r = v.as_i64().filter(|r| *r >= 0)?;
                i.rank = Some(i32::try_from(r).ok()?);
            }
            // For the workflow's hooks, which a plain Medusa does not have.
            "additional_data" if v.is_null() || v.is_object() => {}
            _ => return None,
        }
    }
    Some(i)
}

/// The answer's tree: a query with `fields` only, which the admin read answers.
pub(super) fn answer_node(parts: &Parts) -> Option<Node> {
    let mut q = plain_query(parts.uri.query())?;
    let node = take_fields(&mut q, RETRIEVE_CONFIG);
    (q.is_empty() && checked(&node, RETRIEVE_CONFIG)).then_some(node)
}

/// The category read again: `{ product_category }`, or `{}` when it is not there. Once the row is
/// written the request cannot go to Medusa: a read the reader declines (it was checked on the same
/// fields before, so it should not) is a 500.
pub(super) async fn answer(state: &Shared, id: &str, node: &Node) -> Answer {
    let page = Page {
        limit: 1,
        offset: 0,
    };
    let found = fetch(&state.db, Some(id), &Default::default(), &page, node, false).await?;
    Ok(Some(
        found
            .and_then(|(mut cats, _)| match cats.pop() {
                Some(cat) => reply(StatusCode::OK, json!({ "product_category": cat })),
                None => reply(StatusCode::OK, json!({})),
            })
            .unwrap_or_else(|| {
                medusa_http::json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "code": "unknown_error", "type": "unknown_error",
                         "message": "An unknown error occurred." }),
                )
            }),
    ))
}

/// Whether a live category other than `except` has this handle (the unique index).
async fn handle_taken(
    tx: &mut sqlx::PgConnection,
    handle: &str,
    except: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from product_category where deleted_at is null and handle = $1 \
         and id <> $2)",
    )
    .bind(handle)
    .bind(except)
    .fetch_one(&mut *tx)
    .await
}

/// The repository's `500 invalid_argument` for a parent that is not live.
fn no_parent(id: &str) -> Response {
    medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({ "type": "invalid_argument",
                 "message": format!("Parent category with id: '{id}' does not exist") }),
    )
}

/// The live siblings under `parent` (`None`: the roots) ranked from `from` up to `to` (excluded;
/// no end when `None`) move by `by`, their `updated_at` set: the repository's reranks.
async fn shift(
    tx: &mut sqlx::PgConnection,
    parent: Option<&str>,
    from: i32,
    to: Option<i32>,
    by: i32,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update product_category set rank = rank + $4, updated_at = $5 \
         where deleted_at is null and parent_category_id is not distinct from $1 \
         and rank >= $2 and ($3::int is null or rank < $3)",
    )
    .bind(parent)
    .bind(from)
    .bind(to)
    .bind(by)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// The number of live categories under `parent` (`None`: the roots).
async fn siblings(tx: &mut sqlx::PgConnection, parent: Option<&str>) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select count(*) from product_category where deleted_at is null \
         and parent_category_id is not distinct from $1",
    )
    .bind(parent)
    .fetch_one(&mut *tx)
    .await
}

fn events(module: &'static str, workflow: &'static str, action: &str, id: &str) -> Published {
    let mut published = Published::new();
    published.module(module, "product", "product_category", action, id);
    published.workflow(workflow, id);
    published
}

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(state, req, "create category", |s, p, b| async move {
        create_category(&s, &p, &b).await
    })
    .await
}

async fn create_category(state: &Shared, parts: &Parts, body: &[u8]) -> Answer {
    let Some(object) = object_body(parts, body) else {
        return Ok(None);
    };
    let valid = validated(parts, &object, &CATEGORY_CREATE, &Q_CATEGORY);
    let Some(i) = input(&object) else {
        return Ok(None);
    };
    let Some(name) = i.name.clone() else {
        return Ok(None);
    };
    let Some(node) = answer_node(parts) else {
        return Ok(None);
    };
    let Some(events_bus) = prelude(state, parts).await else {
        return Ok(None);
    };
    let handle = match i.handle.clone() {
        Some(h) => h,
        None => match kebab_case(&name) {
            Some(h) => h,
            None => return Ok(None),
        },
    };
    // `entry.parent_category_id || null`: an empty id would count as a root but be stored as
    // given; not checked.
    let parent = i.parent_category_id.clone().flatten();
    if parent.as_deref() == Some("") {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    // The repository's `create` checks the parent; the handle's unique index refuses the row
    // only at the flush, after it.
    let parent_mpath: Option<String> = match &parent {
        Some(p) => {
            let found: Option<String> = sqlx::query_scalar(
                "select mpath from product_category where id = $1 and deleted_at is null",
            )
            .bind(p)
            .fetch_optional(&mut *tx)
            .await?;
            match found {
                Some(m) => Some(m),
                None if valid => return Ok(Some(no_parent(p))),
                None => return Ok(None),
            }
        }
        None => None,
    };
    if handle_taken(&mut tx, &handle, "").await? {
        return Ok(if valid {
            already_exists("product_category", "handle", &handle)
        } else {
            None
        });
    }
    let siblings: i64 = sqlx::query_scalar(
        "select count(*) from product_category where deleted_at is null \
         and parent_category_id is not distinct from $1",
    )
    .bind(&parent)
    .fetch_one(&mut *tx)
    .await?;
    let Ok(max_rank) = i32::try_from(siblings) else {
        return Ok(None);
    };
    let rank = i.rank.map_or(max_rank, |r| r.min(max_rank));
    let at = super::catalog_writes::now();
    if rank < max_rank {
        // `rerankSiblingsAfterCreation`: the live siblings from that rank on move down one.
        shift(&mut tx, parent.as_deref(), rank, None, 1, at).await?;
    }
    let id = new_id("pcat");
    let mpath = match parent_mpath {
        Some(m) => format!("{m}.{id}"),
        None => id.clone(),
    };
    sqlx::query(
        "insert into product_category (id, name, description, handle, mpath, is_active, \
         is_internal, rank, parent_category_id, created_at, updated_at, metadata, external_id) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10, $11, $12)",
    )
    .bind(&id)
    .bind(&name)
    .bind(i.description.clone().unwrap_or_default())
    .bind(&handle)
    .bind(&mpath)
    .bind(i.is_active.unwrap_or(false))
    .bind(i.is_internal.unwrap_or(false))
    .bind(rank)
    .bind(&parent)
    .bind(at)
    .bind(i.metadata.clone().flatten().map(Value::Object))
    .bind(i.external_id.clone().flatten())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    events(
        "product.product-category.created",
        "product-category.created",
        "created",
        &id,
    )
    .emit(events_bus, "category created")
    .await;
    answer(state, &id, &node).await
}

/// `/admin/product-categories/:id`: the read in [`super::categories`], the update and the delete
/// here, every other method forwarded.
pub async fn one(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::categories::retrieve(State(state), Path(id), req).await;
    }
    if method == Method::POST {
        return auth_routes::with_body(state, req, "update category", |s, p, b| async move {
            update_category(&s, &p, &b, &id).await
        })
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(state, req, "delete category", |s, p, b| async move {
            delete_category(&s, &p, &b, &id).await
        })
        .await;
    }
    state.upstream.forward(req).await
}

async fn update_category(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(object) = object_body(parts, body) else {
        return Ok(None);
    };
    let valid = validated(parts, &object, &CATEGORY_UPDATE, &Q_CATEGORY);
    let Some(i) = input(&object) else {
        return Ok(None);
    };
    if i.handle.as_deref() == Some("") {
        return Ok(None);
    }
    let Some(node) = answer_node(parts) else {
        return Ok(None);
    };
    let Some(events_bus) = prelude(state, parts).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row: Option<Value> = sqlx::query_scalar(
        "select to_jsonb(c) from product_category c where id = $1 and deleted_at is null \
         for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(Value::Object(row)) = row else {
        // The workflow updates what its selector finds: nothing, and it publishes nothing; the
        // route's read finds nothing either and answers `{ product_category: undefined }`.
        return Ok(if valid {
            reply(StatusCode::OK, json!({}))
        } else {
            None
        });
    };
    let stored_parent = row
        .get("parent_category_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let Some(stored_rank) = row
        .get("rank")
        .and_then(Value::as_i64)
        .and_then(|r| i32::try_from(r).ok())
    else {
        return Ok(None);
    };
    let Some(stored_mpath) = row.get("mpath").and_then(Value::as_str).map(str::to_owned) else {
        return Ok(None);
    };
    // A new parent moves the category in the tree (`update`'s second branch); a rank alone
    // reranks its siblings (the third).
    let moved = i
        .parent_category_id
        .as_ref()
        .filter(|p| **p != stored_parent)
        .cloned();
    let mut tree: Option<(Option<String>, String, i32)> = None;
    if let Some(new_parent) = &moved {
        if new_parent.as_deref() == Some(id) || new_parent.as_deref() == Some("") {
            return Ok(None);
        }
        // Its descendants' paths would be rewritten too: not ported.
        let descendants: bool = sqlx::query_scalar(
            "select exists(select 1 from product_category where mpath like $1 || '.%')",
        )
        .bind(&stored_mpath)
        .fetch_one(&mut *tx)
        .await?;
        if descendants || !valid {
            return Ok(None);
        }
        let base = match new_parent {
            Some(p) => {
                let found: Option<String> = sqlx::query_scalar(
                    "select mpath from product_category where id = $1 and deleted_at is null",
                )
                .bind(p)
                .fetch_optional(&mut *tx)
                .await?;
                match found {
                    Some(m) => Some(m),
                    None => return Ok(Some(no_parent(p))),
                }
            }
            None => None,
        };
        let count = siblings(&mut tx, new_parent.as_deref()).await?;
        let Ok(count) = i32::try_from(count) else {
            return Ok(None);
        };
        let rank = i.rank.map_or(count, |r| r.min(count));
        let mpath = match base {
            Some(b) => format!("{b}.{id}"),
            None => id.to_owned(),
        };
        tree = Some((new_parent.clone(), mpath, rank));
    }
    let new_rank = match (&tree, i.rank) {
        (Some((_, _, r)), _) => Some(*r),
        (None, Some(r)) => {
            let count = siblings(&mut tx, stored_parent.as_deref()).await?;
            let Ok(count) = i32::try_from(count) else {
                return Ok(None);
            };
            Some(r.min(count - 1))
        }
        (None, None) => None,
    };
    let new: Vec<(&str, Value)> = [
        ("name", i.name.clone().map(Value::String)),
        ("description", i.description.clone().map(Value::String)),
        ("handle", i.handle.clone().map(Value::String)),
        ("is_internal", i.is_internal.map(Value::Bool)),
        ("is_active", i.is_active.map(Value::Bool)),
        (
            "external_id",
            i.external_id
                .clone()
                .map(|e| e.map_or(Value::Null, Value::String)),
        ),
        (
            "metadata",
            i.metadata
                .clone()
                .map(|m| m.map_or(Value::Null, Value::Object)),
        ),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| (k, v)))
    .collect();
    let changed = tree.is_some()
        || new_rank.is_some_and(|r| r != stored_rank)
        || new
            .iter()
            .any(|(k, v)| row.get(*k).unwrap_or(&Value::Null) != v);
    if !changed {
        // The ORM finds nothing to write; the workflow still publishes its events.
        tx.commit().await?;
        events(
            "product.product-category.updated",
            "product-category.updated",
            "updated",
            id,
        )
        .emit(events_bus, "category updated")
        .await;
        return answer(state, id, &node).await;
    }
    if let Some(h) = &i.handle
        && handle_taken(&mut tx, h, id).await?
    {
        return Ok(if valid {
            already_exists("product_category", "handle", h)
        } else {
            None
        });
    }
    let at = super::catalog_writes::now();
    match (&tree, new_rank) {
        (Some((parent, _, rank)), _) => {
            let count = i32::try_from(siblings(&mut tx, parent.as_deref()).await?).unwrap_or(0);
            if *rank < count {
                // `rerankSiblingsAfterCreation` under the new parent.
                shift(&mut tx, parent.as_deref(), *rank, None, 1, at).await?;
            }
            // `rerankSiblingsAfterDeletion` under the old one.
            shift(
                &mut tx,
                stored_parent.as_deref(),
                stored_rank + 1,
                None,
                -1,
                at,
            )
            .await?;
        }
        // `rerankAllSiblings`.
        (None, Some(rank)) if rank > stored_rank => {
            shift(
                &mut tx,
                stored_parent.as_deref(),
                stored_rank + 1,
                Some(rank + 1),
                -1,
                at,
            )
            .await?;
        }
        (None, Some(rank)) if rank < stored_rank => {
            shift(
                &mut tx,
                stored_parent.as_deref(),
                rank,
                Some(stored_rank),
                1,
                at,
            )
            .await?;
        }
        _ => {}
    }
    let (set_tree, parent, mpath) = match &tree {
        Some((parent, mpath, _)) => (true, parent.clone(), Some(mpath.clone())),
        None => (false, None, None),
    };
    sqlx::query(
        "update product_category set name = coalesce($2, name), \
         description = coalesce($3, description), handle = coalesce($4, handle), \
         is_internal = coalesce($5, is_internal), is_active = coalesce($6, is_active), \
         external_id = case when $7 then $8 else external_id end, \
         metadata = case when $9 then $10 else metadata end, updated_at = $11, \
         rank = coalesce($12, rank), \
         parent_category_id = case when $13 then $14 else parent_category_id end, \
         mpath = coalesce($15, mpath) where id = $1",
    )
    .bind(id)
    .bind(&i.name)
    .bind(&i.description)
    .bind(&i.handle)
    .bind(i.is_internal)
    .bind(i.is_active)
    .bind(i.external_id.is_some())
    .bind(i.external_id.clone().flatten())
    .bind(i.metadata.is_some())
    .bind(i.metadata.clone().flatten().map(Value::Object))
    .bind(at)
    .bind(new_rank)
    .bind(set_tree)
    .bind(parent)
    .bind(mpath)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    events(
        "product.product-category.updated",
        "product-category.updated",
        "updated",
        id,
    )
    .emit(events_bus, "category updated")
    .await;
    answer(state, id, &node).await
}

async fn delete_category(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    if !is_id(id) || parts.uri.query().is_some() || !body.is_empty() {
        return Ok(None);
    }
    let Some(events_bus) = prelude(state, parts).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row: Option<(Option<String>, i32)> = sqlx::query_as(
        "select parent_category_id, rank from product_category \
         where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((parent, rank)) = row else {
        return Ok(Some(crate::medusa_http::not_found(format!(
            "ProductCategory with id: {id} was not found"
        ))));
    };
    let children: bool = sqlx::query_scalar(
        "select exists(select 1 from product_category \
         where parent_category_id = $1 and deleted_at is null)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if children {
        return Ok(Some(medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({ "type": "not_allowed", "message": format!(
                "Deleting ProductCategory ({id}) with category children is not allowed"
            ) }),
        )));
    }
    let at = super::catalog_writes::now();
    sqlx::query(
        "update product_category set rank = rank - 1, updated_at = $3 where deleted_at is null \
         and parent_category_id is not distinct from $1 and rank > $2",
    )
    .bind(&parent)
    .bind(rank)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    sqlx::query("update product_category set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    events(
        "product.product-category.deleted",
        "product-category.deleted",
        "deleted",
        id,
    )
    .emit(events_bus, "category deleted")
    .await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "product_category", "deleted": true }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_as_the_validator_takes_it() {
        let ok = input(
            json!({"name": "A", "rank": 2, "parent_category_id": null, "metadata": {"a": 1}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ok.rank, Some(2));
        assert_eq!(ok.parent_category_id, Some(None));
        for bad in [
            json!({"name": "A", "rank": 1.5}),
            json!({"name": "A", "rank": -1}),
            json!({"name": 1}),
            json!({"name": "A", "additional_data": 1}),
        ] {
            assert!(input(bad.as_object().unwrap()).is_none(), "{bad}");
        }
    }
}
