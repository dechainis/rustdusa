//! `GET /admin/price-lists` and `/:id` (`remoteQuery`, `price_list`), with `fields`.
//!
//! After the query, the route reshapes each list (`transformPriceList`, `admin/price-lists/
//! helpers.js`): `rules` is built from `price_list_rules` (`{ [attribute]: value || [] }`, a later
//! rule of the same attribute wins) and appended last, `prices` is mapped
//! (`buildPriceSetPricesForCore`) and `price_list_rules` is deleted. Without `price_list_rules`
//! in the fields, `rules` is `undefined` and left out.
//!
//! Lists not deleted, ordered by `id`, `limit` 50. A retrieve by an unknown id answers
//! `404 Price list with id: <id> was not found`.
//!
//! Left to Medusa: `prices` (each price's `variant_id` comes from the product module through the
//! price set's link), rules picked without both their `attribute` and their `value`, any other
//! relation, filters, `q` and `order`.

use super::{answerable, page_reply};
use crate::store::{or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, fields::Node, graph::Graph, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const DEFAULT_LIMIT: i64 = 50;
const LIST_CONFIG: &str = "admin/price-lists#listPriceListQueryConfig";
pub(crate) const RETRIEVE_CONFIG: &str = "admin/price-lists#retrivePriceListQueryConfig";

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
                    "select id from price_list where deleted_at is null \
                     order by id asc limit {} offset {}",
                    page.limit, page.offset
                );
                let (ids, count) = tokio::try_join!(
                    sqlx::query_scalar::<_, String>(&ids_sql).fetch_all(&state.db),
                    sqlx::query_scalar::<_, i64>(
                        "select count(*) from price_list where deleted_at is null"
                    )
                    .fetch_one(&state.db)
                )?;
                Ok(price_lists(&state.db, &ids, &node)
                    .await?
                    .and_then(|lists| {
                        page_reply("price_lists", lists, count, page.offset, page.limit)
                    }))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin price lists", answer).await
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
                    "select id from price_list where deleted_at is null and id = $1",
                )
                .bind(&id)
                .fetch_optional(&state.db)
                .await?;
                let Some(found) = found else {
                    return Ok(Some(medusa_http::not_found(format!(
                        "Price list with id: {id} was not found"
                    ))));
                };
                Ok(price_lists(&state.db, &[found], &node)
                    .await?
                    .and_then(|mut lists| lists.pop())
                    .and_then(|list| reply(StatusCode::OK, json!({ "price_list": list }))))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin price list", answer).await
}

/// The trees answered here: the list's own fields, and its rules with both their attribute and
/// their value.
pub(crate) fn checked(node: &Node) -> bool {
    let plain_relation = ["prices", "price_list_rules"];
    !node
        .fields
        .iter()
        .any(|f| plain_relation.contains(&f.as_str()))
        && node.children.iter().all(|(name, rules)| {
            name == "price_list_rules"
                && rules.children.is_empty()
                && (rules.star()
                    || ["attribute", "value"]
                        .iter()
                        .all(|f| rules.fields.iter().any(|x| x == f)))
        })
}

pub(crate) async fn price_lists(
    db: &PgPool,
    ids: &[String],
    node: &Node,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    let Some(lists) = Graph::new(db, "pricing")
        .fetch("PriceList", ids, node)
        .await?
    else {
        return Ok(None);
    };
    Ok(lists.iter().map(transform).collect())
}

/// `transformPriceList`, for a list read without `prices`.
fn transform(list: &Value) -> Option<Value> {
    let Value::Object(m) = list else { return None };
    let mut out: Map<String, Value> = m.clone();
    if let Some(found) = out.remove("price_list_rules") {
        let mut rules = Map::new();
        for rule in found.as_array()? {
            let attribute = rule.get("attribute")?.as_str()?;
            let value = match rule.get("value") {
                None | Some(Value::Null) | Some(Value::Bool(false)) => json!([]),
                Some(Value::String(s)) if s.is_empty() => json!([]),
                Some(Value::Number(n)) if n.as_f64() == Some(0.0) => json!([]),
                Some(v) => v.clone(),
            };
            rules.insert(attribute.to_owned(), value);
        }
        out.insert("rules".into(), Value::Object(rules));
    }
    Some(Value::Object(out))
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
        assert!(checked(&tree(Some("id,title,*price_list_rules"))));
        assert!(!checked(&tree(Some("id,price_list_rules.value"))));
        assert!(!checked(&tree(Some("+prices.amount"))));
        assert!(!checked(&tree(Some("id,prices"))));
    }

    #[test]
    fn rules_replace_the_rule_rows() {
        let list = json!({"id": "plist_1", "price_list_rules": [
            {"value": ["cg_1"], "attribute": "customer.groups.id"},
            {"value": null, "attribute": "region_id"}
        ], "title": "Sale"});
        assert_eq!(
            transform(&list).unwrap().to_string(),
            r#"{"id":"plist_1","title":"Sale","rules":{"customer.groups.id":["cg_1"],"region_id":[]}}"#
        );
    }
}
