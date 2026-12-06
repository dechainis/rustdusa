//! `GET /admin/reservations` and `/admin/reservations/:id` (`api/admin/reservations`):
//! `remoteQuery` on the inventory module's `reservation`, not deleted, ordered by `id`, `limit` 20.
//! A retrieve of an unknown id answers `404 Reservation with id: <id> was not found`.
//!
//! The defaults name the reservation's columns and its `inventory_item` with the item route's
//! defaults prefixed: `inventory_item.reserved_quantity` and `inventory_item.stocked_quantity`
//! are the item's lazy formulas (see [`crate::admin_catalog::inventory`]), and
//! `inventory_item.*location_levels` is not a relation path for Medusa's parser (a field named
//! `*location_levels`, which the item does not have): the item comes without its levels.
//!
//! Answered: the reservation's fields and its item's picked field by field. Left to Medusa:
//! filters, `q`, `order`, `with_deleted`, a level with `*` (`*inventory_item` writes the formulas
//! as `null`, not checked here), any other relation.

use crate::admin_catalog::{inventory::sums, page_reply};
use crate::store::{is_id, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, fields::Node, graph::Graph, medusa_http, model};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;
use sqlx::PgPool;

const LIST_CONFIG: &str = "admin/reservations#listTransformQueryConfig";
pub(super) const RETRIEVE_CONFIG: &str = "admin/reservations#retrieveTransformQueryConfig";
const DEFAULT_LIMIT: i64 = 20;
const FORMULAS: [&str; 2] = ["reserved_quantity", "stocked_quantity"];

/// The inventory module's joiner aliases (`joiner-config.js`): `inventory_item` is one, so an
/// item picked field by field brings the reservation's `inventory_item_id` after its fields and
/// its own `id` last, as Medusa's planner injects them (`injectJoinKeys`).
static JOINER_ALIASES: &[(&str, &str)] = &[
    ("inventory", "inventory_items"),
    ("inventory", "inventory_item"),
    ("inventory", "inventory"),
    ("inventory", "reservation"),
    ("inventory", "reservations"),
    ("inventory", "reservation_item"),
    ("inventory", "reservation_items"),
    ("inventory", "inventory_level"),
    ("inventory", "inventory_levels"),
];

/// The trees answered: fields picked one by one, and the item under them the same way; a plain
/// field naming a relation is left to Medusa.
pub(super) fn checked(node: &Node) -> bool {
    let plain = |entity: &str, n: &Node| {
        let e = model::entity("inventory", entity);
        !n.star()
            && n.fields.iter().all(|f| {
                e.prop(f)
                    .is_none_or(|p| p.is_scalar() || p.is_foreign_key())
            })
    };
    plain("ReservationItem", node)
        && node.children.iter().all(|(name, child)| {
            name == "inventory_item" && child.children.is_empty() && plain("InventoryItem", child)
        })
}

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, DEFAULT_LIMIT)?;
        let node = take_fields(&mut q, LIST_CONFIG);
        (q.is_empty() && checked(&node)).then_some((page, node))
    });
    let answer = match parsed {
        Some((page, node))
            if crate::admin::admin_user(&state, req.headers())
                .await
                .is_some() =>
        {
            async {
                let ids_sql = format!(
                    "select id from reservation_item where deleted_at is null \
                     order by id asc limit {} offset {}",
                    page.limit, page.offset
                );
                let (ids, count) = tokio::try_join!(
                    sqlx::query_scalar::<_, String>(&ids_sql).fetch_all(&state.db),
                    sqlx::query_scalar::<_, i64>(
                        "select count(*) from reservation_item where deleted_at is null"
                    )
                    .fetch_one(&state.db)
                )?;
                let rows = reservations(&state.db, &ids, &node).await?;
                Ok(rows.and_then(|rows| {
                    page_reply("reservations", rows, count, page.offset, page.limit)
                }))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin reservations", answer).await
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
        Some(node)
            if is_id(&id)
                && crate::admin::admin_user(&state, req.headers())
                    .await
                    .is_some() =>
        {
            async {
                let found: Option<String> = sqlx::query_scalar(
                    "select id from reservation_item where deleted_at is null and id = $1",
                )
                .bind(&id)
                .fetch_optional(&state.db)
                .await?;
                let Some(found) = found else {
                    return Ok(Some(medusa_http::not_found(format!(
                        "Reservation with id: {id} was not found"
                    ))));
                };
                let rows = reservations(&state.db, &[found], &node).await?;
                Ok(rows
                    .and_then(|mut rows| rows.pop())
                    .and_then(|row| reply(StatusCode::OK, json!({ "reservation": row }))))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin reservation", answer).await
}

/// The reservations with these ids, in this order, with their items' formulas where the tree
/// names them; `None` when the reader declines.
pub(super) async fn reservations(
    db: &PgPool,
    ids: &[String],
    node: &Node,
) -> Result<Option<Vec<serde_json::Value>>, sqlx::Error> {
    let mut graph = Graph::new(db, "inventory").with_joiner_aliases(JOINER_ALIASES);
    if let Some(item) = node.child("inventory_item") {
        let items: Vec<String> = sqlx::query_scalar(
            "select distinct inventory_item_id from reservation_item where id = any($1)",
        )
        .bind(ids)
        .fetch_all(db)
        .await?;
        for formula in FORMULAS {
            if !item.fields.iter().any(|f| f == formula) {
                continue;
            }
            let Some(values) = sums(db, &items, formula).await? else {
                return Ok(None);
            };
            graph = graph.with_computed("InventoryItem", formula, values);
        }
    }
    graph.fetch("ReservationItem", ids, node).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields;

    fn tree(f: Option<&str>) -> Node {
        fields::tree(&fields::select(f, model::route(LIST_CONFIG)))
    }

    #[test]
    fn what_is_answered() {
        assert!(checked(&tree(None)));
        assert!(checked(&tree(Some("id,quantity"))));
        assert!(checked(&tree(Some(
            "id,inventory_item.sku,inventory_item.stocked_quantity"
        ))));
        assert!(!checked(&tree(Some("*inventory_item"))));
        assert!(!checked(&tree(Some("*"))));
        assert!(!checked(&tree(Some("id,inventory_item"))));
        assert!(!checked(&tree(Some(
            "id,inventory_item.location_levels.id"
        ))));
        assert!(!checked(&tree(Some("id,inventory_item.location_levels"))));
    }
}
