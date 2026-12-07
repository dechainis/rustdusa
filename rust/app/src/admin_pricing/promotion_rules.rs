//! A promotion's rules: `GET /admin/promotions/:id/:rule_type`,
//! `GET /admin/promotions/rule-value-options/:rule_type/:rule_attribute_id` and the create half
//! of `POST /admin/promotions/:id/{rules,target-rules,buy-rules}/batch`
//! (`@medusajs/medusa/dist/api/admin/promotions`, `batchPromotionRulesWorkflow` and the promotion
//! module's `addPromotionRules`, `addPromotionTargetRules`). Notes:
//! `rust/research/promotion-rules.md`.
//!
//! ## `GET /admin/promotions/:id/:rule_type`
//!
//! `validateRuleType` first (`400 Invalid param rule_type (<type>)` unless the type with `-` made
//! `_` is `rules`, `target_rules` or `buy_rules`), then `remoteQuery` on `promotion` with
//! `variables: { id }` (the id only, not the code; no not found: an unknown id reads nothing) and
//! the route's default fields. The rule attributes are `getRuleAttributesMap` (see
//! [`super::rule_options`]) for the promotion's own type, application method type and target
//! type, or the query's when there is no promotion, read with the type **as sent**:
//! `target_rules` passes the check, finds no attributes and throws a `TypeError` (a 500, answered
//! here with Medusa's generic body). An unknown query key is the validator's 400.
//!
//! The answer: first one entry per "disguised" attribute (`currency_code` on `rules`,
//! `apply_to_quantity` and `buy_rules_min_quantity` on buy-get target and buy rules) that is
//! required or has a value on the application method; then the promotion's rules of that type
//! whose `attribute` is one of the attributes' `value`, each spread over its attribute
//! (`{ ...attribute, ...rule }`, so the rule's `id` takes the attribute's place), with
//! `attribute_label` and `operator_label` (`In`, `Equals`, `Not In`, else the operator itself).
//! The values of both get a label from the attribute's entity (`ruleQueryConfigurations`: a
//! region's `name`, a currency's `name`, a country's `display_name`...), read by `remoteQuery`
//! with the values as a filter: rows not deleted; a value nobody has keeps itself as label. A
//! rule of a "hydrate" attribute (`currency_code`) only labels, it is not listed.
//!
//! Answered here for a plain admin bearer token and a query with at most `promotion_type`,
//! `application_method_type` and `application_method_target_type`, once each; `fields` (it
//! changes the promotion read) and anything else go to Medusa, as does a promotion the generic
//! reader declines.
//!
//! ## `GET /admin/promotions/rule-value-options/:rule_type/:rule_attribute_id`
//!
//! `validateRuleType`, then `validateRuleAttribute` with the map built from
//! `application_method_target_type` alone (`400 Invalid rule attribute - <id>`), then
//! `query.graph` on the attribute's entity with its label and value columns: rows not deleted,
//! ordered by the primary key, `limit` 100 by default, the answer `{ values: [{ label, value }],
//! count, offset, limit }`. `value=<v>` filters the value column; `value=` alone is not renamed
//! and makes `query.graph` throw (a 500) on entities without a `value` property. The product
//! attribute adds `estimate_count` when the `index_engine` feature flag is on: answered here
//! when [`crate::config`] says the flag is off. Left to Medusa: `q` over searchable relations,
//! `order` and anything else in the query.
//!
//! ## `POST /admin/promotions/:id/{rules,target-rules,buy-rules}/batch`
//!
//! The workflow runs the create, update and delete branches in parallel and publishes
//! `promotion.rules_updated` with `{ id, rule_type, created, updated, deleted }` (ids). Answered
//! here: a body with only `create` (a non-empty list; `update` and `delete` absent or empty), no
//! query string, a live promotion (with its application method for target rules). Each rule as
//! `AdminCreatePromotionRule` takes it (strict: `operator` one of the module's, `attribute` a
//! non-empty string, `description` a string or null, `values` a string or a list of strings) is
//! one `promotion_rule` row joined to the promotion (`promotion_promotion_rule`) or to its
//! application method (`application_method_target_rules`), then one `promotion_rule_value` per
//! value. Module events: `promotion.promotion-rule.created` per rule, then
//! `promotion.promotion-rule-value.created` per value, after the workflow's event, as recorded.
//! The answer is `refetchBatchRules`: the created rules read again with the route's fields
//! (ordered by id), `updated: []`, `deleted: { ids: [], object: "promotion-rule", deleted:
//! true }`.
//!
//! Buy rules go to the application method's `application_method_buy_rules` and need a buy-get
//! promotion (the module's `Can't add buy rules to a standard promotion` is left to Medusa), as
//! recorded in `scenarios/catalog-small.json`.
//!
//! Left to Medusa: updates and deletes of rules, `fields`, and every error (an unknown promotion is the module's
//! `retrieve` 404, raised in two parallel branches).

use super::{Published, object_body, writable};
use crate::admin_customers::JOINER_ALIASES;
use crate::store::{is_id, new_id, or_forward, plain_query, reply, take_fields};
use crate::{Shared, auth_routes, graph::Graph, model};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

const RETRIEVE_CONFIG: &str = "admin/promotions#retrieveTransformQueryConfig";
const RULE_CONFIG: &str = "admin/promotions#retrieveRuleTransformQueryConfig";
const QUERY_KEYS: [&str; 3] = [
    "promotion_type",
    "application_method_type",
    "application_method_target_type",
];

/// `ruleQueryConfigurations`: the entity of an attribute's values, by attribute id: module,
/// entity, label column, value column.
const VALUE_SOURCES: [(&str, &str, &str, &str, &str); 11] = [
    ("region", "region", "Region", "name", "id"),
    ("currency_code", "currency", "Currency", "name", "code"),
    ("customer_group", "customer", "CustomerGroup", "name", "id"),
    ("sales_channel", "sales_channel", "SalesChannel", "name", "id"),
    ("country", "region", "Country", "display_name", "iso_2"),
    ("product", "product", "Product", "title", "id"),
    (
        "product_category",
        "product",
        "ProductCategory",
        "name",
        "id",
    ),
    (
        "product_collection",
        "product",
        "ProductCollection",
        "title",
        "id",
    ),
    ("product_type", "product", "ProductType", "value", "id"),
    ("product_tag", "product", "ProductTag", "value", "id"),
    (
        "shipping_option_type",
        "fulfillment",
        "ShippingOptionType",
        "label",
        "id",
    ),
];

struct Source {
    module: &'static str,
    entity_name: &'static str,
    entity: &'static model::Entity,
    label: &'static str,
    value: &'static str,
}

fn source(attribute_id: &str) -> Option<Source> {
    let (_, module, entity, label, value) = VALUE_SOURCES
        .iter()
        .find(|(id, ..)| *id == attribute_id)?;
    Some(Source {
        module,
        entity_name: entity,
        entity: model::entity(module, entity),
        label,
        value,
    })
}

fn live(entity: &model::Entity) -> &'static str {
    if entity.soft_delete {
        "deleted_at is null"
    } else {
        "true"
    }
}

/// `validateRuleType`'s error, for a type made of plain characters (an encoded one is left to
/// Medusa rather than trust two decoders to agree).
fn invalid_rule_type(rule_type: &str) -> Option<Response> {
    let plain = !rule_type.is_empty()
        && rule_type
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !plain {
        return None;
    }
    reply(
        StatusCode::BAD_REQUEST,
        json!({
            "type": "invalid_data",
            "message": format!("Invalid param rule_type ({rule_type})"),
        }),
    )
}

/// The type passes `validateRuleType`.
fn valid_rule_type(rule_type: &str) -> bool {
    ["rules", "target_rules", "buy_rules"].contains(&rule_type.replace('-', "_").as_str())
}

// ---------------------------------------------------------------------------------------------
// GET /admin/promotions/:id/:rule_type
// ---------------------------------------------------------------------------------------------

pub async fn rules_of_type(
    State(state): State<Shared>,
    Path((id, rule_type)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    // `validateAndTransformQuery(AdminGetPromotionRuleTypeParams)` refuses first.
    if super::admin(&state, req.headers())
        && let crate::validation::Outcome::Invalid(refused) = crate::validation::check_query(
            req.uri().query(),
            &crate::validation::schemas::Q_PROMOTION_RULE_TYPE,
        )
    {
        return refused;
    }
    let query = plain_query(req.uri().query())
        .filter(|q| q.keys().all(|k| QUERY_KEYS.contains(&k.as_str())));
    let answer = match query {
        Some(q) if super::admin(&state, req.headers()) && is_id(&id) => {
            rules_answer(&state, &id, &rule_type, &q).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "promotion rules", answer).await
}

async fn rules_answer(
    state: &Shared,
    id: &str,
    rule_type: &str,
    q: &HashMap<String, String>,
) -> Result<Option<Response>, sqlx::Error> {
    if !valid_rule_type(rule_type) {
        return Ok(invalid_rule_type(rule_type));
    }
    // The map is read with the type as sent: the underscored forms find nothing and the route
    // throws a `TypeError` after its read (with the default fields, which never fail): Medusa's
    // generic 500.
    if !["rules", "target-rules", "buy-rules"].contains(&rule_type) {
        return Ok(Some(crate::medusa_http::json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({
                "code": "unknown_error",
                "type": "unknown_error",
                "message": "An unknown error occurred.",
            }),
        )));
    }
    let mut no_query = HashMap::new();
    let node = take_fields(&mut no_query, RETRIEVE_CONFIG);
    let found: Option<String> =
        sqlx::query_scalar("select id from promotion where id = $1 and deleted_at is null")
            .bind(id)
            .fetch_optional(&state.db)
            .await?;
    let promotion = match found {
        Some(found) => {
            let Some(mut read) = Graph::new(&state.db, "promotion")
                .with_joiner_aliases(JOINER_ALIASES)
                .fetch("Promotion", &[found], &node)
                .await?
            else {
                return Ok(None);
            };
            match read.pop() {
                Some(p) => Some(p),
                None => return Ok(None),
            }
        }
        None => None,
    };
    let method = promotion.as_ref().and_then(|p| p.get("application_method"));
    let pick = |own: Option<&Value>, key: &str| -> Option<String> {
        match own {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => q.get(key).filter(|s| !s.is_empty()).cloned(),
        }
    };
    let promotion_type = pick(promotion.as_ref().and_then(|p| p.get("type")), "promotion_type");
    let method_type = pick(method.and_then(|m| m.get("type")), "application_method_type");
    let target_type = pick(
        method.and_then(|m| m.get("target_type")),
        "application_method_target_type",
    );
    let attributes = super::rule_options::rule_attributes(
        rule_type,
        promotion_type.as_deref(),
        method_type.as_deref(),
        target_type.as_deref(),
    );

    let stored: Vec<Value> = match rule_type {
        "rules" => promotion.as_ref().and_then(|p| p.get("rules")),
        "target-rules" => method.and_then(|m| m.get("target_rules")),
        _ => method.and_then(|m| m.get("buy_rules")),
    }
    .and_then(Value::as_array)
    .cloned()
    .unwrap_or_default();
    let method_id = method.and_then(|m| m.get("id")).and_then(Value::as_str);
    let stored = match method_id {
        Some(method_id) if rule_type != "rules" && !stored.is_empty() => {
            match joined_order(&state.db, rule_type, method_id, stored).await? {
                Some(stored) => stored,
                None => return Ok(None),
            }
        }
        _ => stored,
    };

    // Entries of `transformedRules`, and whether each is a stored rule still to be listed.
    let mut listed: Vec<Map<String, Value>> = Vec::new();
    for attr in attributes.iter().filter(|a| a["disguised"] == true) {
        let attr_id = attr["id"].as_str().unwrap_or_default();
        let record = method.and_then(|m| m.get(attr_id));
        let values = if attr["field_type"] == "number" {
            // `undefined` without a promotion: the key is left out.
            record.cloned()
        } else {
            match record {
                Some(Value::String(s)) if !s.is_empty() => {
                    Some(json!([{ "label": s, "value": s }]))
                }
                Some(v) if truthy(v) => return Ok(None),
                _ => Some(json!([])),
            }
        };
        let required = attr.get("required").and_then(Value::as_bool).unwrap_or(true);
        if !(required || record.is_some_and(truthy)) {
            continue;
        }
        let mut entry = attr.as_object().cloned().unwrap_or_default();
        // `id: undefined` and `value: undefined` keep their places and are not written.
        entry.shift_remove("id");
        entry.shift_remove("value");
        entry.insert("attribute".into(), attr_id.into());
        entry.insert("attribute_label".into(), attr["label"].clone());
        entry.insert("operator".into(), "eq".into());
        entry.insert("operator_label".into(), "Equals".into());
        if let Some(values) = values {
            entry.insert("values".into(), values);
        }
        listed.push(entry);
    }

    // The loop over `[...promotionRules, ...transformedRules]`: stored rules first, then the
    // disguised entries (which are labelled in place).
    let disguised = listed.len();
    let mut out_rules = Vec::new();
    let mut work: Vec<(bool, Map<String, Value>)> = stored
        .iter()
        .map(|r| r.as_object().cloned().map(|m| (true, m)))
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    if work.len() != stored.len() {
        return Ok(None);
    }
    work.extend(listed.drain(..).map(|m| (false, m)));
    let mut disguised_done = Vec::with_capacity(disguised);
    for (is_stored, mut rule) in work {
        let attribute = rule.get("attribute").and_then(Value::as_str).map(str::to_owned);
        let found = attributes
            .iter()
            .find(|a| a["value"].as_str().is_some() && a["value"].as_str() == attribute.as_deref());
        let labelled = match found {
            Some(attr) => match source(attr["id"].as_str().unwrap_or_default()) {
                Some(src) => {
                    if !label_values(&state.db, &src, &mut rule).await? {
                        return Ok(None);
                    }
                    Some(attr)
                }
                None => None,
            },
            None => None,
        };
        if !is_stored {
            disguised_done.push(rule);
            continue;
        }
        let Some(attr) = labelled else { continue };
        if attr.get("hydrate") == Some(&Value::Bool(true)) {
            continue;
        }
        let mut merged = attr.as_object().cloned().unwrap_or_default();
        for (k, v) in rule.iter() {
            merged.insert(k.clone(), v.clone());
        }
        let operator = rule.get("operator").and_then(Value::as_str).unwrap_or_default();
        let operator_label = match operator {
            "in" => "In",
            "eq" => "Equals",
            "ne" => "Not In",
            other => other,
        };
        merged.insert("attribute_label".into(), attr["label"].clone());
        merged.insert("operator_label".into(), operator_label.into());
        out_rules.push(Value::Object(merged));
    }
    let mut rules: Vec<Value> = disguised_done.into_iter().map(Value::Object).collect();
    rules.extend(out_rules);
    Ok(reply(StatusCode::OK, json!({ "rules": rules })))
}

/// The order Medusa reads an application method's target or buy rules in. With
/// `*application_method.target_rules` and `...target_rules.values.value` in the fields, the ORM
/// loads them with one joined statement (the pivot, the rule and its values, the values not
/// filtered by `deleted_at`) and keeps the rows in the order Postgres returns them: rules by
/// their first row, values by row. The same statement is run here, and the reader's rules and
/// values are put in its order. `None` (forward) when the two do not hold the same rules and
/// values.
async fn joined_order(
    db: &sqlx::PgPool,
    rule_type: &str,
    method_id: &str,
    stored: Vec<Value>,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    use sqlx::Row;
    if !is_id(method_id) {
        return Ok(None);
    }
    let pivot = if rule_type == "target-rules" {
        "application_method_target_rules"
    } else {
        "application_method_buy_rules"
    };
    // Medusa's statement as its ORM writes it, with the id inlined as it does.
    let sql = format!(
        r#"select "a0"."promotion_rule_id", "a0"."application_method_id", "p1"."id" as "p1__id", "p1"."description" as "p1__description", "p1"."attribute" as "p1__attribute", "p1"."operator" as "p1__operator", "p1"."created_at" as "p1__created_at", "p1"."updated_at" as "p1__updated_at", "p1"."deleted_at" as "p1__deleted_at", "v2"."id" as "v2__id", "v2"."value" as "v2__value", "v2"."promotion_rule_id" as "v2__promotion_rule_id", "v2"."promotion_rule_id" as "v2__promotion_rule_id", "v2"."created_at" as "v2__created_at", "v2"."updated_at" as "v2__updated_at", "v2"."deleted_at" as "v2__deleted_at" from "{pivot}" as "a0" inner join "promotion_rule" as "p1" on "a0"."promotion_rule_id" = "p1"."id" left join "promotion_rule_value" as "v2" on "p1"."id" = "v2"."promotion_rule_id" where "a0"."application_method_id" in ('{method_id}') and "p1"."deleted_at" is null"#
    );
    let rows = sqlx::query(&sql).fetch_all(db).await?;
    let mut order: Vec<(String, Vec<String>)> = Vec::new();
    for row in &rows {
        let rule_id: String = row.try_get(0)?;
        let value: Option<String> = row.try_get(10)?;
        let at = match order.iter().position(|(id, _)| *id == rule_id) {
            Some(i) => i,
            None => {
                order.push((rule_id, Vec::new()));
                order.len() - 1
            }
        };
        if let Some(v) = value {
            order[at].1.push(v);
        }
    }
    let mut by_id: HashMap<String, Map<String, Value>> = HashMap::new();
    for rule in stored {
        let Value::Object(m) = rule else {
            return Ok(None);
        };
        let Some(id) = m.get("id").and_then(Value::as_str).map(str::to_owned) else {
            return Ok(None);
        };
        by_id.insert(id, m);
    }
    if by_id.len() != order.len() {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(order.len());
    for (id, values) in order {
        let Some(mut rule) = by_id.remove(&id) else {
            return Ok(None);
        };
        let Some(mut have) = rule
            .get("values")
            .and_then(Value::as_array)
            .and_then(|list| {
                list.iter()
                    .map(|v| v.get("value").and_then(Value::as_str).map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
        else {
            return Ok(None);
        };
        let mut want = values.clone();
        have.sort();
        want.sort();
        if have != want {
            return Ok(None);
        }
        let values: Vec<Value> = values.into_iter().map(|v| json!({ "value": v })).collect();
        rule.insert("values".into(), Value::Array(values));
        out.push(Value::Object(rule));
    }
    Ok(Some(out))
}

/// JavaScript truthiness of a value read from the database.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// `promotionRule.values = values.map(v => ({ value, label: labels.get(value) || value }))`.
/// False when the values are not a list of strings this port understands.
async fn label_values(
    db: &sqlx::PgPool,
    src: &Source,
    rule: &mut Map<String, Value>,
) -> Result<bool, sqlx::Error> {
    let Some(values) = rule.get("values") else {
        return Ok(true);
    };
    let Some(list) = values.as_array() else {
        return Ok(false);
    };
    let mut wanted = Vec::with_capacity(list.len());
    for v in list {
        match v.get("value") {
            Some(Value::String(s)) => wanted.push(s.clone()),
            _ => return Ok(false),
        }
    }
    let sql = format!(
        "select \"{v}\"::text, \"{l}\"::text from \"{t}\" where {live} and \"{v}\" = any($1)",
        v = src.value,
        l = src.label,
        t = src.entity.table,
        live = live(src.entity),
    );
    let rows: Vec<(String, Option<String>)> = if wanted.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as(&sql).bind(&wanted).fetch_all(db).await?
    };
    let labels: HashMap<String, Option<String>> = rows.into_iter().collect();
    let labelled = wanted
        .into_iter()
        .map(|value| {
            let label = match labels.get(&value) {
                Some(Some(l)) if !l.is_empty() => l.clone(),
                _ => value.clone(),
            };
            json!({ "value": value, "label": label })
        })
        .collect();
    rule.insert("values".into(), Value::Array(labelled));
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// GET /admin/promotions/rule-value-options/:rule_type/:rule_attribute_id
// ---------------------------------------------------------------------------------------------

pub async fn value_options(
    State(state): State<Shared>,
    Path((rule_type, attribute_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    // `AdminGetPromotionsRuleValueParams`: a page (a `0` limit included), `q`, `value` (a string
    // or an array) and the target type. `fields` is validated and unused (the route asks for
    // the label and value only), and so is `with_deleted`; `order` is left to Medusa.
    let parsed = crate::query_filters::parse(req.uri().query()).and_then(|mut q| {
        let page = crate::query_filters::take_page(&mut q, 100)?;
        crate::query_filters::take_text(&mut q, "fields").ok()?;
        match crate::query_filters::take_text(&mut q, "with_deleted").ok()?.as_deref() {
            None | Some("true" | "false") => {}
            Some(_) => return None,
        }
        let target_type =
            crate::query_filters::take_text(&mut q, "application_method_target_type").ok()?;
        let filters: crate::query_filters::Query = q
            .iter()
            .filter(|(k, _)| k == "value" || k == "q")
            .cloned()
            .collect();
        q.retain(|(k, _)| k != "value" && k != "q");
        // `if (filterableFields.value)`: an empty value is not renamed, and filters a column
        // the entity may not have (see `value_options_answer`).
        let empty_value = filters
            .iter()
            .any(|(k, v)| k == "value" && v.as_str() == Some(""));
        if empty_value && filters.len() != 1 {
            return None;
        }
        q.is_empty()
            .then_some((page, target_type, filters, empty_value))
    });
    let answer = match parsed {
        Some((page, target_type, value, empty_value)) if super::admin(&state, req.headers()) => {
            value_options_answer(
                &state,
                &rule_type,
                &attribute_id,
                target_type.as_deref(),
                value,
                empty_value,
                page,
            )
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "promotion rule values", answer).await
}

async fn value_options_answer(
    state: &Shared,
    rule_type: &str,
    attribute_id: &str,
    target_type: Option<&str>,
    mut query: crate::query_filters::Query,
    empty_value: bool,
    page: crate::store::Page,
) -> Result<Option<Response>, sqlx::Error> {
    if !valid_rule_type(rule_type) {
        return Ok(invalid_rule_type(rule_type));
    }
    let attributes = super::rule_options::rule_attributes(rule_type, None, None, target_type);
    if !attributes.iter().any(|a| a["id"] == attribute_id) {
        let plain = !attribute_id.is_empty()
            && attribute_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !plain {
            return Ok(None);
        }
        return Ok(reply(
            StatusCode::BAD_REQUEST,
            json!({
                "type": "invalid_data",
                "message": format!("Invalid rule attribute - {attribute_id}"),
            }),
        ));
    }
    let Some(src) = source(attribute_id) else {
        return Ok(None);
    };
    // `value=` alone stays a `value` filter: `query.graph` throws on an entity without that
    // property (every source but product types and tags, whose label is `value`), Medusa's
    // generic 500.
    if empty_value {
        if src.label == "value" {
            return Ok(None);
        }
        return Ok(Some(crate::medusa_http::json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({
                "code": "unknown_error",
                "type": "unknown_error",
                "message": "An unknown error occurred.",
            }),
        )));
    }
    // `estimate_count` is added when the `index_engine` feature flag is on (resolved from
    // Medusa's configuration, `crate::config`).
    if attribute_id == "product" && crate::config::flag("index_engine") != Some(false) {
        return Ok(None);
    }
    // `value` becomes a filter on the source's value column; `q` is the source's free text
    // search ([`crate::query_filters`]).
    let value_filter = [crate::query_filters::Filter {
        key: "value",
        column: src.value,
        shape: crate::query_filters::Shape::TextOrList,
    }];
    let spec = crate::query_filters::Spec {
        filters: &value_filter,
        q: true,
        ignores_with_deleted: false,
    };
    let Some(wh) = crate::query_filters::filters(
        &mut query,
        &spec,
        src.module,
        src.entity_name,
        None,
        1,
    ) else {
        return Ok(None);
    };
    let filter = format!(
        "from \"{t}\" where {live}{value_filter}",
        t = src.entity.table,
        live = live(src.entity),
        value_filter = match wh.joined() {
            Some(sql) => format!(" and {sql}"),
            None => String::new(),
        },
    );
    let rows_sql = format!(
        "select \"{l}\"::text, \"{v}\"::text {filter} order by \"{pk}\" asc limit {} offset {}",
        page.limit,
        page.offset,
        l = src.label,
        v = src.value,
        pk = src.entity.pk(),
    );
    let count_sql = format!("select count(*) {filter}");
    let mut rows = sqlx::query_as::<_, (Option<String>, Option<String>)>(&rows_sql);
    let mut count = sqlx::query_scalar::<_, i64>(&count_sql);
    for v in &wh.values {
        rows = rows.bind(v);
        count = count.bind(v);
    }
    let (rows, count) = tokio::try_join!(rows.fetch_all(&state.db), count.fetch_one(&state.db))?;
    let values: Vec<Value> = rows
        .into_iter()
        .map(|(label, value)| json!({ "label": label, "value": value }))
        .collect();
    Ok(reply(
        StatusCode::OK,
        json!({
            "values": values,
            "count": count,
            "offset": page.offset,
            "limit": page.limit,
        }),
    ))
}

// ---------------------------------------------------------------------------------------------
// POST /admin/promotions/:id/{rules,target-rules,buy-rules}/batch
// ---------------------------------------------------------------------------------------------

/// Which batch route: the rule type of the workflow and its pivot.
#[derive(Clone, Copy)]
enum Batch {
    Rules,
    TargetRules,
    BuyRules,
}

pub async fn rules_batch(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    batch_route(state, id, req, Batch::Rules).await
}

pub async fn target_rules_batch(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    batch_route(state, id, req, Batch::TargetRules).await
}

pub async fn buy_rules_batch(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    batch_route(state, id, req, Batch::BuyRules).await
}

async fn batch_route(state: Shared, id: String, req: Request<Body>, batch: Batch) -> Response {
    auth_routes::with_body(
        state,
        req,
        "promotion rules batch",
        |state, parts, body| async move { create_rules(&state, &parts, &body, &id, batch).await },
    )
    .await
}

const OPERATORS: [&str; 7] = ["gte", "lte", "gt", "lt", "eq", "ne", "in"];

/// One rule of `create`, as `AdminCreatePromotionRule` and `validatePromotionRuleAttributes`
/// take it.
struct NewRule {
    operator: &'static str,
    description: Option<String>,
    attribute: String,
    values: Vec<String>,
}

fn plain_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.contains('\0') => Some(s.clone()),
        _ => None,
    }
}

fn new_rule(v: &Value) -> Option<NewRule> {
    let m = v.as_object()?;
    let mut operator = None;
    let mut description = None;
    let mut attribute = None;
    let mut values = None;
    for (key, v) in m {
        match key.as_str() {
            "operator" => {
                let s = v.as_str()?;
                operator = Some(OPERATORS.into_iter().find(|o| *o == s)?);
            }
            "description" => {
                description = match v {
                    Value::Null => None,
                    v => Some(plain_text(v)?),
                }
            }
            "attribute" => attribute = Some(plain_text(v)?).filter(|s| !s.is_empty()),
            "values" => {
                values = Some(match v {
                    Value::Array(a) => a.iter().map(plain_text).collect::<Option<Vec<_>>>()?,
                    v => vec![plain_text(v)?],
                })
            }
            _ => return None,
        }
    }
    Some(NewRule {
        operator: operator?,
        description,
        attribute: attribute?,
        values: values?,
    })
}

/// The `create` list of a body with nothing else to do.
fn creates(body: &Map<String, Value>) -> Option<Vec<NewRule>> {
    let mut create = None;
    for (key, v) in body {
        match key.as_str() {
            "create" => create = Some(v.as_array()?.iter().map(new_rule).collect::<Option<_>>()?),
            "update" | "delete" => {
                if !v.as_array()?.is_empty() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    create.filter(|c: &Vec<NewRule>| !c.is_empty())
}

async fn create_rules(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
    batch: Batch,
) -> Result<Option<Response>, sqlx::Error> {
    if let Some(answer) = super::pricing_depth::rules_batch(
        state,
        parts,
        body,
        id,
        match batch {
            Batch::Rules => "rules",
            Batch::TargetRules => "target_rules",
            Batch::BuyRules => "buy_rules",
        },
    ).await? {
        return Ok(Some(answer));
    }
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    if parts.uri.query().is_some() || !is_id(id) {
        return Ok(None);
    }
    let Some(rules) = object_body(&parts.headers, body).and_then(|b| creates(&b)) else {
        return Ok(None);
    };
    let mut no_query = HashMap::new();
    let node = take_fields(&mut no_query, RULE_CONFIG);

    let mut tx = state.db.begin().await?;
    let owner: Option<String> = match batch {
        Batch::Rules => {
            sqlx::query_scalar(
                "select id from promotion where id = $1 and deleted_at is null for update",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
        }
        Batch::TargetRules => {
            sqlx::query_scalar(
                "select m.id from promotion p join promotion_application_method m \
                   on m.promotion_id = p.id and m.deleted_at is null \
                 where p.id = $1 and p.deleted_at is null for update of p",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
        }
        // `createPromotionRulesAndValues_` refuses buy rules on a standard promotion.
        Batch::BuyRules => {
            sqlx::query_scalar(
                "select m.id from promotion p join promotion_application_method m \
                   on m.promotion_id = p.id and m.deleted_at is null \
                 where p.id = $1 and p.deleted_at is null and p.type = 'buyget' \
                 for update of p",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
        }
    };
    let Some(owner) = owner else {
        return Ok(None);
    };
    let at = super::now();
    let mut rule_ids = Vec::with_capacity(rules.len());
    let mut value_ids = Vec::new();
    for rule in &rules {
        let rule_id = new_id("prorul");
        sqlx::query(
            "insert into promotion_rule (id, description, attribute, operator, created_at, \
               updated_at) values ($1, $2, $3, $4, $5, $5)",
        )
        .bind(&rule_id)
        .bind(&rule.description)
        .bind(&rule.attribute)
        .bind(rule.operator)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        let pivot = match batch {
            Batch::Rules => {
                "insert into promotion_promotion_rule (promotion_id, promotion_rule_id) \
                 values ($1, $2)"
            }
            Batch::TargetRules => {
                "insert into application_method_target_rules (application_method_id, \
                   promotion_rule_id) values ($1, $2)"
            }
            Batch::BuyRules => {
                "insert into application_method_buy_rules (application_method_id, \
                   promotion_rule_id) values ($1, $2)"
            }
        };
        sqlx::query(pivot)
            .bind(&owner)
            .bind(&rule_id)
            .execute(&mut *tx)
            .await?;
        rule_ids.push(rule_id);
    }
    for (rule, rule_id) in rules.iter().zip(&rule_ids) {
        for value in &rule.values {
            let value_id = new_id("prorulval");
            sqlx::query(
                "insert into promotion_rule_value (id, promotion_rule_id, value, created_at, \
                   updated_at) values ($1, $2, $3, $4, $4)",
            )
            .bind(&value_id)
            .bind(rule_id)
            .bind(value)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            value_ids.push(value_id);
        }
    }
    tx.commit().await?;

    let rule_type = match batch {
        Batch::Rules => "rules",
        Batch::TargetRules => "target_rules",
        Batch::BuyRules => "buy_rules",
    };
    // `listPromotionRules({ id })` hands the rules back ordered by id.
    let mut sorted = rule_ids.clone();
    sorted.sort();
    let mut published = Published::new();
    published.workflow(
        "promotion.rules_updated",
        json!({
            "id": id,
            "rule_type": rule_type,
            "created": sorted,
            "updated": [],
            "deleted": [],
        }),
    );
    for rule_id in &rule_ids {
        published.module(
            "promotion.promotion-rule.created",
            "promotion",
            "promotion_rule",
            "created",
            rule_id,
        );
    }
    for value_id in &value_ids {
        published.module(
            "promotion.promotion-rule-value.created",
            "promotion",
            "promotion_rule_value",
            "created",
            value_id,
        );
    }
    published.emit(events, "promotion rules created").await;

    let created = match Graph::new(&state.db, "promotion")
        .with_joiner_aliases(JOINER_ALIASES)
        .fetch("PromotionRule", &sorted, &node)
        .await?
    {
        Some(created) => created,
        // The batch is written: the answer cannot be Medusa's (it would run it again). The rules
        // as they were inserted, in the route's default fields.
        None => {
            let mut by_id: Vec<(&String, &NewRule)> = rule_ids.iter().zip(&rules).collect();
            by_id.sort_by(|a, b| a.0.cmp(b.0));
            by_id
                .into_iter()
                .map(|(id, r)| {
                    json!({
                        "id": id,
                        "description": r.description,
                        "attribute": r.attribute,
                        "operator": r.operator,
                        "values": r.values.iter().map(|v| json!({ "value": v })).collect::<Vec<_>>(),
                    })
                })
                .collect()
        }
    };
    let deleted = json!({ "ids": [], "object": "promotion-rule", "deleted": true });
    Ok(reply(
        StatusCode::OK,
        json!({ "created": created, "updated": [], "deleted": deleted }),
    ))
}

/// The field tree of the batch answer (exposed for the tests).
#[cfg(test)]
fn rule_node() -> crate::fields::Node {
    let mut q = HashMap::new();
    take_fields(&mut q, RULE_CONFIG)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_bodies() {
        let ok = json!({ "create": [
            { "attribute": "region.id", "operator": "in", "values": ["a", "b"] },
            { "attribute": "x", "operator": "eq", "values": "c", "description": null },
        ], "update": [], "delete": [] });
        let rules = creates(ok.as_object().unwrap()).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[1].values, ["c"]);
        for bad in [
            json!({ "create": [] }),
            json!({ "create": [{ "attribute": "", "operator": "in", "values": [] }] }),
            json!({ "create": [{ "attribute": "a", "operator": "nope", "values": [] }] }),
            json!({ "create": [{ "attribute": "a", "operator": "in", "values": [1] }] }),
            json!({ "create": [{ "attribute": "a", "operator": "in", "values": [], "x": 1 }] }),
            json!({ "create": [{ "attribute": "a", "operator": "in", "values": [] }], "delete": ["r"] }),
        ] {
            assert!(creates(bad.as_object().unwrap()).is_none(), "{bad}");
        }
    }

    #[test]
    fn rule_types() {
        assert!(valid_rule_type("target_rules"));
        assert!(valid_rule_type("buy-rules"));
        assert!(!valid_rule_type("nope"));
        assert!(invalid_rule_type("a%20b").is_none());
        assert_eq!(
            rule_node().fields,
            ["id", "description", "attribute", "operator"]
        );
    }
}
