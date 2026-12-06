//! `GET /admin/promotions/rule-attribute-options/:rule_type`: the rule attributes the admin
//! dashboard offers, a fixed list (`admin/promotions/utils/rule-attributes-map.js`,
//! `getRuleAttributesMap`) that depends only on the query.
//!
//! - `validateRuleType`: the type with `-` turned into `_` must be `rules`, `target_rules` or
//!   `buy_rules`, else `400 Invalid param rule_type (<type>)`. The map is then read with the type
//!   as sent: `target_rules` passes the check and finds nothing (`attributes: []`).
//! - `rules`: the customer group, region, country and sales channel attributes, then the currency
//!   code rule, `required: true` only when `application_method_type` is `fixed`.
//! - `target-rules` and `buy-rules`: the shipping option type when
//!   `application_method_target_type` is `shipping_methods`, the product attributes otherwise;
//!   with `promotion_type=buyget`, the quantity rule of each (`apply_to_quantity`,
//!   `buy_rules_min_quantity`) after them.
//!
//! The route reads `req.query` as it came. Answered here for a query with at most those three
//! keys, each once; anything else (another key, `fields`, a repeated key) goes to Medusa.

use crate::Shared;
use crate::store::{or_forward, plain_query, reply};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Value, json};
use std::collections::HashMap;

const QUERY_KEYS: [&str; 3] = [
    "promotion_type",
    "application_method_type",
    "application_method_target_type",
];

pub async fn attributes(
    State(state): State<Shared>,
    Path(rule_type): Path<String>,
    req: Request<Body>,
) -> Response {
    let query = plain_query(req.uri().query())
        .filter(|q| q.keys().all(|k| QUERY_KEYS.contains(&k.as_str())));
    let answer = match query {
        Some(q) if super::admin(&state, req.headers()) => Ok(answer(&rule_type, &q)),
        _ => Ok(None),
    };
    or_forward(&state, req, "promotion rule attributes", answer).await
}

fn answer(rule_type: &str, q: &HashMap<String, String>) -> Option<Response> {
    let valid = ["rules", "target_rules", "buy_rules"];
    if !valid.contains(&rule_type.replace('-', "_").as_str()) {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({
                "type": "invalid_data",
                "message": format!("Invalid param rule_type ({rule_type})"),
            }),
        );
    }
    let get = |k: &str| q.get(k).map(String::as_str);
    let attributes = rule_attributes(
        rule_type,
        get("promotion_type"),
        get("application_method_type"),
        get("application_method_target_type"),
    );
    reply(StatusCode::OK, json!({ "attributes": attributes }))
}

/// `Object.values(operatorsMap)`: `in`, `eq`, `ne`.
fn operators() -> Value {
    json!([
        { "id": "in", "value": "in", "label": "In" },
        { "id": "eq", "value": "eq", "label": "Equals" },
        { "id": "ne", "value": "ne", "label": "Not In" },
    ])
}

fn multiselect(id: &str, value: &str, label: &str) -> Value {
    json!({
        "id": id,
        "value": value,
        "label": label,
        "required": false,
        "field_type": "multiselect",
        "operators": operators(),
    })
}

/// `getRuleAttributesMap(...)[rule_type] || []`.
pub(crate) fn rule_attributes(
    rule_type: &str,
    promotion_type: Option<&str>,
    method_type: Option<&str>,
    target_type: Option<&str>,
) -> Vec<Value> {
    let eq = || json!([{ "id": "eq", "value": "eq", "label": "Equals" }]);
    let targets = || {
        if target_type == Some("shipping_methods") {
            vec![multiselect(
                "shipping_option_type",
                "shipping_methods.shipping_option.shipping_option_type_id",
                "Shipping Option Type",
            )]
        } else {
            vec![
                multiselect("product", "items.product.id", "Product"),
                multiselect(
                    "product_category",
                    "items.product.categories.id",
                    "Product Category",
                ),
                multiselect(
                    "product_collection",
                    "items.product.collection_id",
                    "Product Collection",
                ),
                multiselect("product_type", "items.product.type_id", "Product Type"),
                multiselect("product_tag", "items.product.tags.id", "Product Tag"),
            ]
        }
    };
    let buyget = promotion_type == Some("buyget");
    match rule_type {
        "rules" => vec![
            multiselect("customer_group", "customer.groups.id", "Customer Group"),
            multiselect("region", "region.id", "Region"),
            multiselect("country", "shipping_address.country_code", "Country"),
            multiselect("sales_channel", "sales_channel_id", "Sales Channel"),
            json!({
                "id": "currency_code",
                "value": "currency_code",
                "label": "Currency Code",
                "field_type": "select",
                "required": method_type == Some("fixed"),
                "disguised": true,
                "hydrate": true,
                "operators": eq(),
            }),
        ],
        "target-rules" => {
            let mut list = targets();
            if buyget {
                list.push(json!({
                    "id": "apply_to_quantity",
                    "value": "apply_to_quantity",
                    "label": "Quantity of items promotion will apply to",
                    "field_type": "number",
                    "required": true,
                    "disguised": true,
                    "operators": eq(),
                }));
            }
            list
        }
        "buy-rules" => {
            let mut list = targets();
            if buyget {
                list.push(json!({
                    "id": "buy_rules_min_quantity",
                    "value": "buy_rules_min_quantity",
                    "label": "Minimum quantity of items",
                    "field_type": "number",
                    "required": true,
                    "disguised": true,
                    "operators": eq(),
                }));
            }
            list
        }
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn currency_rule_is_required_for_fixed_amounts() {
        let fixed = rule_attributes("rules", None, Some("fixed"), None);
        assert_eq!(fixed.len(), 5);
        assert_eq!(fixed[4]["required"], true);
        assert_eq!(
            rule_attributes("rules", None, Some("percentage"), None)[4]["required"],
            false
        );
        // `required` keeps its place in the object (`{ ...currencyRule, required: false }`).
        let keys: Vec<_> = fixed[4].as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            [
                "id",
                "value",
                "label",
                "field_type",
                "required",
                "disguised",
                "hydrate",
                "operators"
            ]
        );
    }

    #[test]
    fn underscored_type_passes_and_finds_nothing() {
        assert!(rule_attributes("target_rules", None, None, None).is_empty());
        assert_eq!(rule_attributes("target-rules", None, None, None).len(), 5);
        assert_eq!(
            rule_attributes("buy-rules", Some("buyget"), None, Some("shipping_methods")).len(),
            2
        );
    }
}
