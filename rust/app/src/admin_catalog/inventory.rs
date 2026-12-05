//! `GET /admin/inventory-items` and `/:id` (`remoteQuery`, `inventory_items`), with `fields`.
//!
//! What the inventory module adds to the generic reader, read from
//! `@medusajs/inventory/dist/utils/apply-decorators.js` and checked on a plain Medusa:
//! - an item's `reserved_quantity` and `stocked_quantity` are lazy formulas,
//!   `(SELECT SUM(<column>) FROM inventory_level il WHERE il.inventory_item_id = <item>.id AND
//!   il.deleted_at IS NULL)`, serialized with `Number`: `0` for an item with no level (`Number(null)`).
//!   They are written where the field list names them (the defaults do);
//! - a level read whole (`*location_levels`, the defaults) gets `available_quantity`
//!   (`stocked - reserved`) in its `onInit` hook: written after the level's columns, before the
//!   big numbers read through a getter.
//!
//! Items not deleted, ordered by `id`, `limit` 20. A retrieve by an unknown id answers
//! `404 Inventory item with id: <id> was not found`.
//!
//! Left to Medusa: filters, `q`, `order`; an item read with `*` (the formulas are lazy and hidden,
//! not checked); levels picked field by field (whether `available_quantity` is set then depends on
//! what the ORM loaded, not checked) or with relations under them (`stock_locations` is a link).

use super::{answerable, page_reply};
use crate::store::{js_number, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, fields::Node, graph::Graph, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use std::collections::HashMap;

const DEFAULT_LIMIT: i64 = 20;
const LIST_CONFIG: &str = "admin/inventory-items#listTransformQueryConfig";
pub(crate) const RETRIEVE_CONFIG: &str = "admin/inventory-items#retrieveTransformQueryConfig";
const FORMULAS: [&str; 2] = ["reserved_quantity", "stocked_quantity"];

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, DEFAULT_LIMIT)?;
        let node = take_fields(&mut q, LIST_CONFIG);
        (q.is_empty() && checked(&node)).then_some((page, node))
    });
    let answer = match parsed {
        Some((page, node)) if answerable(&state, req.headers()) => {
            async {
                let ids_sql = format!(
                    "select id from inventory_item where deleted_at is null \
                     order by id asc limit {} offset {}",
                    page.limit, page.offset
                );
                let (ids, count) = tokio::try_join!(
                    sqlx::query_scalar::<_, String>(&ids_sql).fetch_all(&state.db),
                    sqlx::query_scalar::<_, i64>(
                        "select count(*) from inventory_item where deleted_at is null"
                    )
                    .fetch_one(&state.db)
                )?;
                let items = items(&state.db, &ids, &node).await?;
                Ok(items.and_then(|items| {
                    page_reply("inventory_items", items, count, page.offset, page.limit)
                }))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin inventory items", answer).await
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, RETRIEVE_CONFIG);
        (q.is_empty() && checked(&node)).then_some(node)
    });
    let answer = match node {
        Some(node) if answerable(&state, req.headers()) => {
            async {
                let found: Option<String> = sqlx::query_scalar(
                    "select id from inventory_item where deleted_at is null and id = $1",
                )
                .bind(&id)
                .fetch_optional(&state.db)
                .await?;
                let Some(found) = found else {
                    return Ok(Some(medusa_http::not_found(format!(
                        "Inventory item with id: {id} was not found"
                    ))));
                };
                let items = items(&state.db, &[found], &node).await?;
                Ok(items
                    .and_then(|mut items| items.pop())
                    .and_then(|item| reply(StatusCode::OK, json!({ "inventory_item": item }))))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin inventory item", answer).await
}

/// The trees answered here: an item picked field by field, with `location_levels` whole or not
/// at all.
pub(crate) fn checked(node: &Node) -> bool {
    !node.star()
        && !node.fields.iter().any(|f| f == "location_levels")
        && node.children.iter().all(|(name, child)| {
            name == "location_levels" && child.fields == ["*"] && child.children.is_empty()
        })
}

/// The items with these ids, in this order, or `None` when the reader declines.
pub(crate) async fn items(
    db: &PgPool,
    ids: &[String],
    node: &Node,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    let mut graph = Graph::new(db, "inventory");
    for formula in FORMULAS {
        if !node.fields.iter().any(|f| f == formula) {
            continue;
        }
        let Some(values) = sums(db, ids, formula).await? else {
            return Ok(None);
        };
        graph = graph.with_computed("InventoryItem", formula, values);
    }
    let levels = node.child("location_levels").is_some();
    let available = if levels {
        match available(db, ids).await? {
            Some(a) => a,
            None => return Ok(None),
        }
    } else {
        HashMap::new()
    };
    let Some(mut items) = graph.fetch("InventoryItem", ids, node).await? else {
        return Ok(None);
    };
    if levels {
        for item in &mut items {
            let Some(Value::Array(list)) = item.get_mut("location_levels") else {
                return Ok(None);
            };
            for level in list.iter_mut() {
                let Some(with) = with_available(level, &available) else {
                    return Ok(None);
                };
                *level = with;
            }
        }
    }
    Ok(Some(items))
}

/// `Number((SELECT SUM(<column>) ...))` per item id.
pub(crate) async fn sums(
    db: &PgPool,
    ids: &[String],
    column: &str,
) -> Result<Option<HashMap<String, Value>>, sqlx::Error> {
    let sql = format!(
        "select i.id, (select sum(il.{column}) from inventory_level il \
           where il.inventory_item_id = i.id and il.deleted_at is null)::text as n \
         from inventory_item i where i.id = any($1)"
    );
    let mut out = HashMap::new();
    for r in sqlx::query(&sql).bind(ids).fetch_all(db).await? {
        let n: Option<String> = r.get("n");
        let value = match n {
            None => Value::from(0),
            Some(text) => match js_number(&text) {
                Some(v) => v,
                None => return Ok(None),
            },
        };
        out.insert(r.get::<String, _>("id"), value);
    }
    Ok(Some(out))
}

/// `stocked - reserved` per live level of these items.
async fn available(
    db: &PgPool,
    ids: &[String],
) -> Result<Option<HashMap<String, Value>>, sqlx::Error> {
    let mut out = HashMap::new();
    for r in sqlx::query(
        "select id, (stocked_quantity - reserved_quantity)::text as n from inventory_level \
         where inventory_item_id = any($1) and deleted_at is null",
    )
    .bind(ids)
    .fetch_all(db)
    .await?
    {
        let Some(v) = js_number(&r.get::<String, _>("n")) else {
            return Ok(None);
        };
        out.insert(r.get::<String, _>("id"), v);
    }
    Ok(Some(out))
}

/// A level written whole, with `available_quantity` where the `onInit` hook leaves it: after the
/// columns, before `stocked_quantity` (the first big number read through a getter).
fn with_available(level: &Value, available: &HashMap<String, Value>) -> Option<Value> {
    let Value::Object(m) = level else { return None };
    let value = available.get(m.get("id")?.as_str()?)?;
    let mut out = Map::new();
    for (k, v) in m {
        if k == "stocked_quantity" {
            out.insert("available_quantity".into(), value.clone());
        }
        out.insert(k.clone(), v.clone());
    }
    out.contains_key("available_quantity")
        .then_some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{fields, model};

    fn tree(f: Option<&str>) -> Node {
        fields::tree(&fields::select(f, model::route(LIST_CONFIG)))
    }

    #[test]
    fn what_is_answered() {
        assert!(checked(&tree(None)));
        assert!(checked(&tree(Some("id,stocked_quantity"))));
        assert!(checked(&tree(Some("id,*location_levels"))));
        assert!(!checked(&tree(Some("*"))));
        assert!(!checked(&tree(Some("id,location_levels.id"))));
        assert!(!checked(&tree(Some("id,location_levels"))));
        assert!(!checked(&tree(Some("id,*location_levels.stock_locations"))));
    }

    #[test]
    fn available_goes_before_the_getters() {
        let level =
            json!({"id": "l", "deleted_at": null, "stocked_quantity": 5, "reserved_quantity": 2});
        let a = HashMap::from([("l".to_owned(), json!(3))]);
        let out = with_available(&level, &a).unwrap();
        assert_eq!(
            out.to_string(),
            r#"{"id":"l","deleted_at":null,"available_quantity":3,"stocked_quantity":5,"reserved_quantity":2}"#
        );
    }
}
