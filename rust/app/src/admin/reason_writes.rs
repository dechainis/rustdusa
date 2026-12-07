//! Admin API writes of return reasons and refund reasons, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/admin/{return-reasons,refund-reasons}`, the workflows of
//! `@medusajs/core-flows/{return-reason,payment-collection}` and the order and payment modules).
//! See `rust/research/admin-small-writes.md`.
//!
//! - `POST /admin/return-reasons`: `createReturnReasonsWorkflow`, the order module's
//!   `createReturnReasons`: the row, then the ORM's `order.return-reason.created`. The workflow
//!   publishes nothing of its own. The answer is `remoteQuery` on the new id with the request's
//!   `fields`.
//! - `POST /admin/return-reasons/:id`: `updateReturnReasonsWorkflow` by selector; the body must
//!   name both `value` and `label` (the validator's quirk). `order.return-reason.updated`.
//! - `DELETE /admin/return-reasons/:id`: a soft delete, `order.return-reason.deleted`, answered
//!   `{ id, object: "return_reason", deleted: true }`.
//! - `/admin/refund-reasons`: the same three on the payment module (`payment.refund-reason.*`);
//!   the update names any of `label`, `code`, `description`.
//!
//! Answered too: a parent return reason with no row (the foreign key's 404, as `dbErrorMapper`
//! writes it); an update of an id that is not live (a return reason: the workflow updates
//! nothing and the route reads `result[0].id`, a 500; a refund reason: the module's `404
//! RefundReason with id "<id>" not found`); a delete that finds nothing (nothing written or
//! published, the same answer); a refund reason update that changes nothing (the ORM writes and
//! publishes nothing; the row is answered).
//!
//! Left to Medusa: a session cookie or any credential other than an admin bearer token; a query
//! other than `fields` (none at all on a delete, and no body there); a body with a key or value
//! these routes do not take as is (unknown keys, non-strings, NUL, `{}` as an update's metadata);
//! a parent return reason that is soft deleted; a return reason update that changes nothing; a
//! return reason with live children (deleting it leaves them pointing at a deleted row: not
//! checked).

use super::writes::{
    Published, deleted, nullable_metadata, nullable_string, object_body, string, updated_metadata,
};
use crate::admin_customers::{REFUND_REASONS, RETURN_REASONS, Resource, retrieve_by_id};
use crate::{
    Shared,
    auth_routes::with_body,
    fields::Node,
    store::{is_id, new_id, plain_query, take_fields},
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value};

type Answer = Result<Option<Response>, sqlx::Error>;

/// How one kind of reason names itself.
struct Kind {
    read: &'static Resource,
    table: &'static str,
    prefix: &'static str,
    /// The path under `/admin` (for the read after a write that the reader declines).
    path: &'static str,
    /// The module whose ORM publishes the events, and the model in snake case.
    source: &'static str,
    object: &'static str,
    /// `<source>.<model in kebab case>.created`, `.updated`, `.deleted`.
    events: [&'static str; 3],
}

const RETURN: Kind = Kind {
    read: &RETURN_REASONS,
    table: "return_reason",
    prefix: "rr",
    path: "return-reasons",
    source: "order",
    object: "return_reason",
    events: [
        "order.return-reason.created",
        "order.return-reason.updated",
        "order.return-reason.deleted",
    ],
};

const REFUND: Kind = Kind {
    read: &REFUND_REASONS,
    table: "refund_reason",
    prefix: "refr",
    path: "refund-reasons",
    source: "payment",
    object: "refund_reason",
    events: [
        "payment.refund-reason.created",
        "payment.refund-reason.updated",
        "payment.refund-reason.deleted",
    ],
};

/// A column a body sets: text or `jsonb`, `None` for `null`.
#[derive(Clone, PartialEq)]
enum Col {
    Text(Option<String>),
    Json(Option<Value>),
}

/// The columns of a body, in the order the body names them; `None` for any key or value the
/// route's validator would not take as is. `required` keys must all be there.
fn columns(
    body: &Map<String, Value>,
    text: &[&str],
    nullable: &[&str],
    json: &[&str],
    required: &[&str],
) -> Option<Vec<(String, Col)>> {
    let mut out = Vec::new();
    for (key, value) in body {
        let k = key.as_str();
        let col = if text.contains(&k) {
            Col::Text(Some(string(value)?))
        } else if nullable.contains(&k) {
            Col::Text(nullable_string(value)?)
        } else if json.contains(&k) {
            Col::Json(nullable_metadata(value)?.map(Value::Object))
        } else {
            return None;
        };
        out.push((key.clone(), col));
    }
    required
        .iter()
        .all(|r| out.iter().any(|(k, _)| k == r))
        .then_some(out)
}

/// The admin user, the bus and the answer's tree, as every write here needs them: ported routes
/// on, no cookie, a query with `fields` only.
async fn prelude<'a>(
    state: &'a Shared,
    parts: &Parts,
    kind: &Kind,
) -> Option<(&'a crate::events::Events, Node)> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    let mut q = plain_query(parts.uri.query())?;
    let node = take_fields(&mut q, kind.read.one_config);
    if !q.is_empty() {
        return None;
    }
    super::admin_user(state, &parts.headers).await?;
    Some((events, node))
}

/// The row read again with the request's `fields` (`{ <one_key>: ... }`). Once the row is written
/// the request cannot go to Medusa: when the reader declines, Medusa's own retrieve answers it.
pub(crate) async fn answer(
    state: &Shared,
    parts: &Parts,
    read: &Resource,
    path: &str,
    id: &str,
    node: &Node,
) -> Response {
    match retrieve_by_id(&state.db, read, id, node).await {
        Ok(Some(res)) => res,
        answer => {
            if let Err(err) = answer {
                eprintln!("rustdusa: read after a write of {id}: {err}");
            }
            let query = parts
                .uri
                .query()
                .map(|q| format!("?{q}"))
                .unwrap_or_default();
            let mut req = Request::builder()
                .method(Method::GET)
                .uri(format!("/admin/{path}/{id}{query}"))
                .body(Body::empty())
                .expect("request");
            for (name, value) in &parts.headers {
                if name != header::CONTENT_TYPE && name != header::CONTENT_LENGTH {
                    req.headers_mut().append(name, value.clone());
                }
            }
            state.upstream.forward(req).await
        }
    }
}

fn bind_cols<'q>(
    mut q: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    cols: &'q [(String, Col)],
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    for (_, c) in cols {
        q = match c {
            Col::Text(v) => q.bind(v),
            Col::Json(v) => q.bind(v),
        };
    }
    q
}

async fn insert(state: &Shared, parts: &Parts, body: &[u8], kind: &Kind) -> Answer {
    let cols = match kind.table {
        "return_reason" => object_body(parts, body).and_then(|b| {
            columns(
                &b,
                &["value", "label"],
                &["description", "parent_return_reason_id"],
                &["metadata"],
                &["value", "label"],
            )
        }),
        _ => object_body(parts, body).and_then(|b| {
            columns(
                &b,
                &["label", "code"],
                &["description"],
                &[],
                &["label", "code"],
            )
        }),
    };
    let Some(cols) = cols else {
        return Ok(None);
    };
    let Some((events, node)) = prelude(state, parts, kind).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    // A parent with no row at all: the insert's foreign key refuses it (mapped below).
    let mut fk_parent = false;
    for (k, c) in &cols {
        if k == "parent_return_reason_id"
            && let Col::Text(Some(parent)) = c
        {
            let live: bool = sqlx::query_scalar(
                "select exists(select 1 from return_reason where id = $1 and deleted_at is null)",
            )
            .bind(parent)
            .fetch_one(&mut *tx)
            .await?;
            if !live {
                let any: bool = sqlx::query_scalar(
                    "select exists(select 1 from return_reason where id = $1)",
                )
                .bind(parent)
                .fetch_one(&mut *tx)
                .await?;
                if any {
                    return Ok(None);
                }
                fk_parent = true;
            }
        }
    }
    let id = new_id(kind.prefix);
    let names: Vec<String> = cols.iter().map(|(k, _)| format!("\"{k}\"")).collect();
    let marks: Vec<String> = (0..cols.len()).map(|i| format!("${}", i + 3)).collect();
    let sql = format!(
        "insert into \"{}\" (id, created_at, updated_at, {}) values ($1, $2, $2, {})",
        kind.table,
        names.join(", "),
        marks.join(", ")
    );
    let q = sqlx::query(&sql).bind(&id).bind(super::writes::now());
    let inserted = bind_cols(q, &cols).execute(&mut *tx).await;
    if let Err(err) = &inserted
        && let Some(answer) = crate::inventory_depth::db_error(err)
    {
        return Ok(Some(answer));
    }
    inserted?;
    if fk_parent {
        return Ok(None);
    }
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        kind.events[0],
        (kind.source, kind.object, "created"),
        &id,
    );
    published
        .publish(events, &format!("{} {id} created", kind.object))
        .await;
    Ok(Some(answer(state, parts, kind.read, kind.path, &id, &node).await))
}

async fn update(state: &Shared, parts: &Parts, body: &[u8], kind: &Kind, id: &str) -> Answer {
    if !is_id(id) {
        return Ok(None);
    }
    let cols = match kind.table {
        "return_reason" => object_body(parts, body).and_then(|b| {
            columns(
                &b,
                &["value", "label"],
                &["description"],
                &["metadata"],
                &["value", "label"],
            )
        }),
        _ => object_body(parts, body)
            .and_then(|b| columns(&b, &["label", "code"], &["description"], &[], &[])),
    };
    let Some(mut cols) = cols else {
        return Ok(None);
    };
    let Some((events, node)) = prelude(state, parts, kind).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row: Option<Value> = sqlx::query_scalar(&format!(
        "select to_jsonb(r) from \"{}\" r where id = $1 and deleted_at is null for update",
        kind.table
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(Value::Object(row)) = row else {
        return Ok(match kind.table {
            "return_reason" => Some(crate::inventory_depth::unknown_error()),
            _ if row.is_none() => Some(crate::medusa_http::not_found(format!(
                "RefundReason with id \"{id}\" not found"
            ))),
            _ => None,
        });
    };
    let mut changed = false;
    for (k, c) in cols.iter_mut() {
        let stored = row.get(k.as_str()).cloned().unwrap_or(Value::Null);
        match c {
            Col::Text(v) => {
                changed |= stored != v.clone().map(Value::String).unwrap_or(Value::Null);
            }
            Col::Json(v) => {
                let new = v.clone().map(|m| match m {
                    Value::Object(m) => m,
                    _ => Map::new(),
                });
                let stored_opt = (!stored.is_null()).then_some(stored.clone());
                let Some(merged) = updated_metadata(stored_opt, &new) else {
                    return Ok(None);
                };
                changed |= merged.clone().unwrap_or(Value::Null) != stored;
                *v = merged;
            }
        }
    }
    if !changed {
        if kind.table == "return_reason" {
            return Ok(None);
        }
        drop(tx);
        return Ok(Some(answer(state, parts, kind.read, kind.path, id, &node).await));
    }
    let sets: Vec<String> = cols
        .iter()
        .enumerate()
        .map(|(i, (k, _))| format!("\"{k}\" = ${}", i + 3))
        .collect();
    let sql = format!(
        "update \"{}\" set {}, updated_at = $2 where id = $1",
        kind.table,
        sets.join(", ")
    );
    let q = sqlx::query(&sql).bind(id).bind(super::writes::now());
    bind_cols(q, &cols).execute(&mut *tx).await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(kind.events[1], (kind.source, kind.object, "updated"), id);
    published
        .publish(events, &format!("{} {id} updated", kind.object))
        .await;
    Ok(Some(answer(state, parts, kind.read, kind.path, id, &node).await))
}

async fn delete(state: &Shared, parts: &Parts, body: &[u8], kind: &Kind, id: &str) -> Answer {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(events) = super::writes::delete_prelude(state, parts, body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let live: bool = sqlx::query_scalar(&format!(
        "select exists(select 1 from \"{}\" where id = $1 and deleted_at is null)",
        kind.table
    ))
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !live {
        // The soft delete finds nothing: nothing written or published.
        return Ok(Some(deleted(id, kind.object)));
    }
    if kind.table == "return_reason" {
        let children: bool = sqlx::query_scalar(
            "select exists(select 1 from return_reason \
             where parent_return_reason_id = $1 and deleted_at is null)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if children {
            return Ok(None);
        }
    }
    sqlx::query(&format!(
        "update \"{}\" set deleted_at = $2, updated_at = $2 where id = $1",
        kind.table
    ))
    .bind(id)
    .bind(super::writes::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(kind.events[2], (kind.source, kind.object, "deleted"), id);
    published
        .publish(events, &format!("{} {id} deleted", kind.object))
        .await;
    Ok(Some(deleted(id, kind.object)))
}

async fn one(state: Shared, id: String, req: Request<Body>, kind: &'static Kind) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return crate::admin_customers::retrieve(kind.read)(State(state), Path(id), req).await;
    }
    if method == Method::POST {
        return with_body(state, req, kind.object, |s, p, b| async move {
            update(&s, &p, &b, kind, &id).await
        })
        .await;
    }
    if method == Method::DELETE {
        return with_body(state, req, kind.object, |s, p, b| async move {
            delete(&s, &p, &b, kind, &id).await
        })
        .await;
    }
    state.upstream.forward(req).await
}

/// `POST /admin/return-reasons`.
pub async fn create_return_reason(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "create return reason", |s, p, b| async move {
        insert(&s, &p, &b, &RETURN).await
    })
    .await
}

/// `/admin/return-reasons/:id`: the read in [`crate::admin_customers`], the update and deletion.
pub async fn return_reason(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    one(state, id, req, &RETURN).await
}

/// `POST /admin/refund-reasons`.
pub async fn create_refund_reason(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "create refund reason", |s, p, b| async move {
        insert(&s, &p, &b, &REFUND).await
    })
    .await
}

/// `/admin/refund-reasons/:id`: the read in [`crate::admin_customers`], the update and deletion.
pub async fn refund_reason(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    one(state, id, req, &REFUND).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn columns_as_the_validators_take_them() {
        let req = &["value", "label"];
        let ok = columns(
            &body(json!({"value": "a", "label": "A", "description": null})),
            req,
            &["description"],
            &["metadata"],
            req,
        )
        .unwrap();
        assert_eq!(ok.len(), 3);
        assert!(ok[2].1 == Col::Text(None));
        assert!(columns(&body(json!({"value": "a"})), req, &[], &[], req).is_none());
        assert!(columns(&body(json!({"value": 1, "label": "A"})), req, &[], &[], req).is_none());
        assert!(
            columns(
                &body(json!({"value": "a", "label": "A", "x": 1})),
                req,
                &[],
                &[],
                req
            )
            .is_none()
        );
    }
}
