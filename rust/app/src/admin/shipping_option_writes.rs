//! The Admin API writes of shipping options (`api/admin/shipping-options`). Notes:
//! `rust/research/stock-fulfillment.md`.
//!
//! - `POST /admin/shipping-options` (`createShippingOptionsWorkflow`): `validateFulfillmentProvidersStep`
//!   (the provider must be linked to a stock location of the zone's fulfillment set), then the
//!   option in one flush with its new type (`type`) or an existing one (`type_id`) and its rules
//!   (`fulfillment.shipping-option.created`, `.shipping-option-type.created`,
//!   `.shipping-option-rule.created`), a price set with one price per currency
//!   (`pricing.price-set.created`, `pricing.price.created`; `raw_amount` is the amount's
//!   JavaScript text), the link to it (`LinkShippingOptionPriceSet.attached`) and
//!   `shipping-option.created`.
//! - `POST /admin/shipping-options/:id` (`updateShippingOptionsWorkflow`): `name` and `metadata`
//!   (merged) through the module's internal `update` (`fulfillment.shipping-option.updated` when
//!   a column changes), then `shipping-option.updated`, whose `data` is the option's id as a
//!   string (`emitEventStep` on a list of ids).
//! - `DELETE /admin/shipping-options/:id` (`deleteShippingOptionsWorkflow`): the option soft
//!   deleted with its rules (cascade), `removeRemoteLinkStep` dismisses its price set link, which
//!   cascades to the price set and its prices (soft deleted), and `shipping-option.deleted` (the
//!   id as a string) for any id, live or not.
//! - `POST /admin/shipping-options/:id/rules/batch` (`batchShippingOptionRulesWorkflow`): one rule
//!   created (`validateAndNormalizeRules`: `in` / `nin` take a list, the other operators a
//!   non-empty string), rules hard deleted by id (`fulfillment.shipping-option-rule.deleted`), no
//!   workflow event. The answer lists the created rules with the default fields that exist
//!   (`id`, `attribute`, `operator`), `updated: []`, and `deleted.ids`: the ids given, or, when
//!   the body has no `delete`, the workflow's unresolved step output as Express writes it
//!   (`{ "__type": "Symbol(WorkflowWorkflowData)" }`), a quirk kept as it is.
//!
//! The options are answered read again (`refetchShippingOption`, `query.graph`) as
//! `GET /admin/shipping-options/:id` answers them; when the reader declines after the write,
//! Medusa's own retrieve answers.
//!
//! Left to Medusa: `calculated` prices, prices by region or with rules, currency codes not in
//! lower case, amounts JavaScript would print otherwise; a zone, profile, type or provider this
//! port cannot find linked and live (Medusa's errors); on update, `data` on an option that has
//! some (the ORM merges it), `metadata: {}`, prices, rules, types, profiles and providers; a
//! delete whose price set has rules, price list prices or deleted prices; rule updates, more than
//! one rule created at once, unknown or deleted rule ids, an empty list; `fields` on the batch.

use super::writes::{Published, delete_prelude, deleted, object_body};
use crate::admin_customers::{SHIPPING_OPTIONS, retrieve_by_id, retrieve_node};
use crate::store::{is_id, new_id};
use crate::{Shared, auth_routes, events::Events, fields::Node, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

type Answer = Result<Option<Response>, sqlx::Error>;

const MODULE: &str = "fulfillment";

const PRICE_SET_LINK: super::writes::Link = super::writes::Link {
    table: "shipping_option_price_set",
    prefix: "sops",
    source: "FulfillmentShippingOptionPricingPriceSetLink",
    object: "LinkShippingOptionPriceSet",
    attached: "LinkShippingOptionPriceSet.attached",
    detached: "LinkShippingOptionPriceSet.detached",
};

/// `RuleOperator`.
const OPERATORS: [&str; 8] = ["in", "eq", "ne", "gt", "gte", "lt", "lte", "nin"];

// ---------------------------------------------------------------------------------------------
// Bodies

/// A rule as `AdminCreateShippingOptionRule` and `validateRule` take it: its value as stored
/// (a JSON string, or a list of strings for `in` / `nin`).
#[derive(Debug, PartialEq)]
struct Rule {
    attribute: String,
    operator: String,
    value: Value,
}

fn rule(v: &Value) -> Option<Rule> {
    let m = v.as_object()?;
    if m.len() != 3 {
        return None;
    }
    let attribute = super::writes::string(m.get("attribute")?)?;
    let operator = m.get("operator")?.as_str()?;
    if attribute.is_empty() || !OPERATORS.contains(&operator) {
        return None;
    }
    let value = m.get("value")?;
    let ok = match (operator, value) {
        ("in" | "nin", Value::Array(list)) => list
            .iter()
            .all(|s| s.as_str().is_some_and(|s| !s.contains('\0'))),
        ("in" | "nin", _) => false,
        (_, Value::String(s)) => !s.is_empty() && !s.contains('\0'),
        _ => false,
    };
    ok.then(|| Rule {
        attribute,
        operator: operator.to_owned(),
        value: value.clone(),
    })
}

/// The new type of an option (`AdminCreateShippingOptionTypeObject`, strict).
#[derive(Debug, PartialEq)]
struct NewType {
    label: String,
    description: Option<String>,
    code: String,
}

#[derive(Debug, PartialEq)]
enum Kind {
    New(NewType),
    Existing(String),
}

#[derive(Debug, PartialEq)]
struct NewOption {
    name: String,
    zone: String,
    profile: String,
    provider: String,
    kind: Kind,
    /// `(currency_code, amount as text)`.
    prices: Vec<(String, String)>,
    rules: Vec<Rule>,
    data: Option<Map<String, Value>>,
    metadata: Option<Map<String, Value>>,
}

fn new_type(v: &Value) -> Option<NewType> {
    let m = v.as_object()?;
    if !m
        .keys()
        .all(|k| ["label", "description", "code"].contains(&k.as_str()))
    {
        return None;
    }
    let s = super::writes::string;
    Some(NewType {
        label: s(m.get("label")?)?,
        description: match m.get("description") {
            None => None,
            Some(v) => Some(s(v)?),
        },
        code: s(m.get("code")?)?,
    })
}

fn price(v: &Value) -> Option<(String, String)> {
    let m = v.as_object()?;
    if m.len() != 2 {
        return None;
    }
    let currency = m.get("currency_code")?.as_str()?;
    if currency.len() != 3 || !currency.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let amount = crate::admin_catalog::product_writes::amount_text(m.get("amount")?)?;
    Some((currency.to_owned(), amount))
}

fn record(v: &Value) -> Option<Map<String, Value>> {
    crate::store::customer_writes::metadata(v)
}

fn option_body(body: &Map<String, Value>) -> Option<NewOption> {
    const KEYS: [&str; 11] = [
        "name",
        "service_zone_id",
        "shipping_profile_id",
        "data",
        "price_type",
        "provider_id",
        "type",
        "type_id",
        "prices",
        "rules",
        "metadata",
    ];
    if !body.keys().all(|k| KEYS.contains(&k.as_str())) {
        return None;
    }
    if body.get("price_type")?.as_str()? != "flat" {
        return None;
    }
    let s = |k: &str| super::writes::string(body.get(k)?);
    let kind = match (body.get("type"), body.get("type_id")) {
        (Some(t), None) => Kind::New(new_type(t)?),
        (None, Some(id)) => Kind::Existing(super::writes::string(id)?),
        _ => return None,
    };
    let prices = body
        .get("prices")?
        .as_array()?
        .iter()
        .map(price)
        .collect::<Option<Vec<_>>>()?;
    let mut currencies: Vec<&String> = prices.iter().map(|(c, _)| c).collect();
    currencies.sort();
    currencies.dedup();
    if currencies.len() != prices.len() {
        return None;
    }
    let rules = match body.get("rules") {
        None => Vec::new(),
        Some(v) => v
            .as_array()?
            .iter()
            .map(rule)
            .collect::<Option<Vec<_>>>()?,
    };
    Some(NewOption {
        name: s("name")?,
        zone: s("service_zone_id")?,
        profile: s("shipping_profile_id")?,
        provider: s("provider_id")?,
        kind,
        prices,
        rules,
        data: match body.get("data") {
            None => None,
            Some(v) => Some(record(v)?),
        },
        metadata: match body.get("metadata") {
            None => None,
            Some(v) => Some(record(v)?),
        },
    })
}

// ---------------------------------------------------------------------------------------------
// Shared

/// Medusa's bus, no cookie, an admin, and the retrieve's `fields` (the answer is read again).
async fn prelude<'a>(state: &'a Shared, parts: &Parts) -> Option<(&'a Events, Node)> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    let node = retrieve_node(parts.uri.query(), &SHIPPING_OPTIONS)?;
    crate::admin::admin_user(state, &parts.headers).await?;
    Some((events, node))
}

/// `validateFulfillmentProvidersStep`: the provider is linked to a live stock location of the
/// live set of the live zone.
async fn provider_at_zone(
    tx: &mut Transaction<'_, Postgres>,
    zone: &str,
    provider: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from service_zone z \
           join fulfillment_set fs on fs.id = z.fulfillment_set_id and fs.deleted_at is null \
           join location_fulfillment_set lfs on lfs.fulfillment_set_id = fs.id \
             and lfs.deleted_at is null \
           join stock_location sl on sl.id = lfs.stock_location_id and sl.deleted_at is null \
           join location_fulfillment_provider lfp on lfp.stock_location_id = sl.id \
             and lfp.deleted_at is null and lfp.fulfillment_provider_id = $2 \
           join fulfillment_provider fp on fp.id = lfp.fulfillment_provider_id \
             and fp.deleted_at is null \
         where z.id = $1 and z.deleted_at is null)",
    )
    .bind(zone)
    .bind(provider)
    .fetch_one(&mut **tx)
    .await
}

/// The option read again, as `GET /admin/shipping-options/:id` reads it; Medusa's own retrieve
/// when the reader declines.
async fn answer(state: &Shared, parts: &Parts, id: &str, node: &Node) -> Response {
    match retrieve_by_id(&state.db, &SHIPPING_OPTIONS, id, node).await {
        Ok(Some(res)) => res,
        other => {
            if let Err(e) = other {
                eprintln!("rustdusa: read of shipping option {id} after a write: {e}");
            }
            let query = parts
                .uri
                .query()
                .map(|q| format!("?{q}"))
                .unwrap_or_default();
            let mut req = Request::builder()
                .method(Method::GET)
                .uri(format!("/admin/shipping-options/{id}{query}"))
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

/// A workflow event whose `data` is the bare id (`emitEventStep` on a list of ids).
fn id_event(published: &mut Published, name: &'static str, id: &str) {
    published.workflow(name, id);
    if let Some(e) = published.events.last_mut() {
        e.data = json!(id);
    }
}

async fn insert_rule(
    tx: &mut Transaction<'_, Postgres>,
    option: &str,
    rule: &Rule,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<String, sqlx::Error> {
    let id = new_id("sorul");
    sqlx::query(
        "insert into shipping_option_rule (id, attribute, operator, value, shipping_option_id, \
           created_at, updated_at) values ($1, $2, $3, $4, $5, $6, $6)",
    )
    .bind(&id)
    .bind(&rule.attribute)
    .bind(&rule.operator)
    .bind(&rule.value)
    .bind(option)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

// ---------------------------------------------------------------------------------------------
// Create

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    if req.method() != Method::POST {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(state, req, "create shipping option", |s, p, b| async move {
        create_option(&s, &p, &b).await
    })
    .await
}

async fn create_option(state: &Shared, parts: &Parts, body: &[u8]) -> Answer {
    let Some(new) = object_body(parts, body).and_then(|b| option_body(&b)) else {
        return Ok(None);
    };
    let Some((events, node)) = prelude(state, parts).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    if !provider_at_zone(&mut tx, &new.zone, &new.provider).await? {
        return Ok(None);
    }
    let profile: i64 = sqlx::query_scalar(
        "select count(*) from shipping_profile where id = $1 and deleted_at is null",
    )
    .bind(&new.profile)
    .fetch_one(&mut *tx)
    .await?;
    if profile != 1 {
        return Ok(None);
    }
    if let Kind::Existing(type_id) = &new.kind {
        let found: i64 = sqlx::query_scalar(
            "select count(*) from shipping_option_type where id = $1 and deleted_at is null",
        )
        .bind(type_id)
        .fetch_one(&mut *tx)
        .await?;
        if found != 1 {
            return Ok(None);
        }
    }
    let mut published = Published::new();
    let at = super::writes::now();
    let type_id = match &new.kind {
        Kind::Existing(id) => id.clone(),
        Kind::New(t) => {
            let id = new_id("sotype");
            sqlx::query(
                "insert into shipping_option_type (id, label, description, code, created_at, \
                   updated_at) values ($1, $2, $3, $4, $5, $5)",
            )
            .bind(&id)
            .bind(&t.label)
            .bind(&t.description)
            .bind(&t.code)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            published.module(
                "fulfillment.shipping-option-type.created",
                (MODULE, "shipping_option_type", "created"),
                &id,
            );
            id
        }
    };
    let id = new_id("so");
    sqlx::query(
        "insert into shipping_option (id, name, price_type, service_zone_id, \
           shipping_profile_id, provider_id, data, metadata, shipping_option_type_id, \
           created_at, updated_at) values ($1, $2, 'flat', $3, $4, $5, $6, $7, $8, $9, $9)",
    )
    .bind(&id)
    .bind(&new.name)
    .bind(&new.zone)
    .bind(&new.profile)
    .bind(&new.provider)
    .bind(new.data.clone().map(Value::Object))
    .bind(new.metadata.clone().map(Value::Object))
    .bind(&type_id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    published.module(
        "fulfillment.shipping-option.created",
        (MODULE, "shipping_option", "created"),
        &id,
    );
    for r in &new.rules {
        let rule_id = insert_rule(&mut tx, &id, r, at).await?;
        published.module(
            "fulfillment.shipping-option-rule.created",
            (MODULE, "shipping_option_rule", "created"),
            &rule_id,
        );
    }
    let price_at = super::writes::now();
    let set_id = new_id("pset");
    sqlx::query("insert into price_set (id, created_at, updated_at) values ($1, $2, $2)")
        .bind(&set_id)
        .bind(price_at)
        .execute(&mut *tx)
        .await?;
    published.module(
        "pricing.price-set.created",
        ("pricing", "price_set", "created"),
        &set_id,
    );
    for (currency, amount) in &new.prices {
        let price_id = new_id("price");
        sqlx::query(
            "insert into price (id, price_set_id, currency_code, raw_amount, rules_count, \
               amount, created_at, updated_at) values ($1, $2, $3, $4, 0, $5::numeric, $6, $6)",
        )
        .bind(&price_id)
        .bind(&set_id)
        .bind(currency)
        .bind(json!({ "value": amount, "precision": 20 }))
        .bind(amount)
        .bind(price_at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "pricing.price.created",
            ("pricing", "price", "created"),
            &price_id,
        );
    }
    let link_id = new_id(PRICE_SET_LINK.prefix);
    sqlx::query(
        "insert into shipping_option_price_set (shipping_option_id, price_set_id, id) \
         values ($1, $2, $3)",
    )
    .bind(&id)
    .bind(&set_id)
    .bind(&link_id)
    .execute(&mut *tx)
    .await?;
    published.link(&PRICE_SET_LINK, "attached", PRICE_SET_LINK.attached, &[link_id]);
    tx.commit().await?;
    published.workflow("shipping-option.created", &id);
    published
        .publish(events, &format!("shipping option {id} created"))
        .await;
    Ok(Some(answer(state, parts, &id, &node).await))
}

// ---------------------------------------------------------------------------------------------
// Update and delete

/// `/admin/shipping-options/:id`: the read as before, the update and the deletion here.
// ported: GET, POST, DELETE
pub async fn option(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return crate::admin_customers::retrieve(&SHIPPING_OPTIONS)(State(state), Path(id), req)
            .await;
    }
    if !is_id(&id) || (method != Method::POST && method != Method::DELETE) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(state, req, "shipping option", |s, p, b| async move {
        if method == Method::POST {
            update_option(&s, &p, &b, &id).await
        } else {
            delete_option(&s, &p, &b, &id).await
        }
    })
    .await
}

async fn update_option(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    if body.is_empty()
        || !body
            .keys()
            .all(|k| ["name", "metadata", "data"].contains(&k.as_str()))
    {
        return Ok(None);
    }
    let name = match body.get("name") {
        None => None,
        Some(v) => match super::writes::string(v) {
            Some(s) => Some(s),
            None => return Ok(None),
        },
    };
    let metadata = match body.get("metadata") {
        None => None,
        Some(v) => match record(v) {
            Some(m) if !m.is_empty() => Some(m),
            _ => return Ok(None),
        },
    };
    let data = match body.get("data") {
        None => None,
        Some(v) => match record(v) {
            Some(m) => Some(m),
            None => return Ok(None),
        },
    };
    let Some((events, node)) = prelude(state, parts).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let Some(row) = sqlx::query(
        "select name, metadata, data, price_type, service_zone_id, provider_id \
         from shipping_option where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let provider: Option<String> = row.get("provider_id");
    let Some(provider) = provider else {
        return Ok(None);
    };
    if row.get::<String, _>("price_type") != "flat"
        || !provider_at_zone(&mut tx, &row.get::<String, _>("service_zone_id"), &provider).await?
    {
        return Ok(None);
    }
    let stored_name: String = row.get("name");
    let stored_metadata: Option<Value> = row.get("metadata");
    let stored_data: Option<Value> = row.get("data");
    if data.is_some() && stored_data.as_ref().is_some_and(|d| !d.is_null()) {
        return Ok(None);
    }
    let new_metadata = match &metadata {
        None => stored_metadata.clone(),
        Some(m) => match super::writes::updated_metadata(stored_metadata.clone(), &Some(m.clone()))
        {
            Some(Some(v)) => Some(v),
            _ => return Ok(None),
        },
    };
    let new_name = name.unwrap_or_else(|| stored_name.clone());
    let new_data = match data {
        None => stored_data.clone(),
        Some(d) => Some(Value::Object(d)),
    };
    let mut published = Published::new();
    if new_name != stored_name || new_metadata != stored_metadata || new_data != stored_data {
        sqlx::query(
            "update shipping_option set name = $2, metadata = $3, data = $4, updated_at = $5 \
             where id = $1",
        )
        .bind(id)
        .bind(&new_name)
        .bind(&new_metadata)
        .bind(&new_data)
        .bind(super::writes::now())
        .execute(&mut *tx)
        .await?;
        published.module(
            "fulfillment.shipping-option.updated",
            (MODULE, "shipping_option", "updated"),
            id,
        );
    }
    tx.commit().await?;
    id_event(&mut published, "shipping-option.updated", id);
    published
        .publish(events, &format!("shipping option {id} updated"))
        .await;
    Ok(Some(answer(state, parts, id, &node).await))
}

async fn delete_option(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(events) = delete_prelude(state, parts, body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let live: Option<bool> = sqlx::query_scalar(
        "select deleted_at is null from shipping_option where id = $1 for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let links: Vec<(String, String)> = sqlx::query_as(
        "select id, price_set_id from shipping_option_price_set \
         where shipping_option_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let mut published = Published::new();
    if live != Some(true) {
        if !links.is_empty() {
            return Ok(None);
        }
        tx.commit().await?;
        id_event(&mut published, "shipping-option.deleted", id);
        published
            .publish(events, &format!("shipping option {id} deleted"))
            .await;
        return Ok(Some(deleted(id, "shipping_option")));
    }
    // The price sets the link cascades to: live, with live prices of their own and no rules.
    for (_, set) in &links {
        let (set_live, odd): (Option<bool>, i64) = sqlx::query_as(
            "select (select deleted_at is null from price_set where id = $1), \
                    (select count(*) from price p where p.price_set_id = $1 \
                       and (p.deleted_at is not null or p.price_list_id is not null \
                            or exists(select 1 from price_rule r where r.price_id = p.id)))",
        )
        .bind(set)
        .fetch_one(&mut *tx)
        .await?;
        if set_live != Some(true) || odd > 0 {
            return Ok(None);
        }
    }
    let at = super::writes::now();
    sqlx::query("update shipping_option set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    published.module(
        "fulfillment.shipping-option.deleted",
        (MODULE, "shipping_option", "deleted"),
        id,
    );
    super::fulfillment_set_writes::cascade_option_rules(&mut tx, id, at, &mut published).await?;
    let link_ids = super::writes::soft_delete_links(
        &mut tx,
        &PRICE_SET_LINK,
        "shipping_option_id",
        id,
        None,
        super::writes::now(),
    )
    .await?;
    published.link(&PRICE_SET_LINK, "detached", PRICE_SET_LINK.detached, &link_ids);
    for (_, set) in &links {
        let set_at = super::writes::now();
        sqlx::query("update price_set set deleted_at = $2, updated_at = $2 where id = $1")
            .bind(set)
            .bind(set_at)
            .execute(&mut *tx)
            .await?;
        published.module(
            "pricing.price-set.deleted",
            ("pricing", "price_set", "deleted"),
            set,
        );
        let prices: Vec<String> = sqlx::query_scalar(
            "update price set deleted_at = $2, updated_at = $3 where price_set_id = $1 \
             returning id",
        )
        .bind(set)
        .bind(set_at)
        .bind(super::writes::now())
        .fetch_all(&mut *tx)
        .await?;
        for price in &prices {
            published.module(
                "pricing.price.deleted",
                ("pricing", "price", "deleted"),
                price,
            );
        }
    }
    tx.commit().await?;
    id_event(&mut published, "shipping-option.deleted", id);
    published
        .publish(events, &format!("shipping option {id} deleted"))
        .await;
    Ok(Some(deleted(id, "shipping_option")))
}

// ---------------------------------------------------------------------------------------------
// Rules in batch

pub async fn rules_batch(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if req.method() != Method::POST || !is_id(&id) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(state, req, "shipping option rules", |s, p, b| async move {
        batch(&s, &p, &b, &id).await
    })
    .await
}

/// `{ create?: [one rule], delete?: [ids] }`, at least one of them, nothing else.
fn batch_body(body: &Map<String, Value>) -> Option<(Option<Rule>, Option<Vec<String>>)> {
    if body.is_empty() || !body.keys().all(|k| k == "create" || k == "delete") {
        return None;
    }
    let create = match body.get("create") {
        None => None,
        Some(v) => match v.as_array()?.as_slice() {
            [one] => Some(rule(one)?),
            _ => return None,
        },
    };
    let delete = match body.get("delete") {
        None => None,
        Some(v) => {
            let ids = super::writes::distinct_strings(v)?;
            if ids.is_empty() {
                return None;
            }
            Some(ids)
        }
    };
    Some((create, delete))
}

/// The batch bodies whose answer is an error the workflow raises before writing anything: one
/// rule to update that has no row (`updateShippingOptionRules`' 404), or one rule to create with
/// `in`/`nin` and a string value (the module's `validateRule`). `None` for anything else.
async fn batch_refusal(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    body: &Map<String, Value>,
) -> Result<Option<Response>, sqlx::Error> {
    if body.len() != 1 {
        return Ok(None);
    }
    if let Some(Value::Array(list)) = body.get("update")
        && let [Value::Object(one)] = list.as_slice()
        && let Some(Value::String(rule_id)) = one.get("id")
    {
        let mut rest = one.clone();
        rest.remove("id");
        if rule(&Value::Object(rest)).is_none() {
            return Ok(None);
        }
        let exists: bool =
            sqlx::query_scalar("select exists(select 1 from shipping_option_rule where id = $1)")
                .bind(rule_id)
                .fetch_one(&mut **tx)
                .await?;
        return Ok((!exists).then(|| {
            medusa_http::not_found(format!(
                "ShippingOptionRule with id \"{rule_id}\" not found"
            ))
        }));
    }
    if let Some(Value::Array(list)) = body.get("create")
        && let [Value::Object(one)] = list.as_slice()
        && one.len() == 3
        && matches!(one.get("attribute"), Some(Value::String(a)) if !a.is_empty())
        && matches!(one.get("operator"), Some(Value::String(o)) if o == "in" || o == "nin")
        && matches!(one.get("value"), Some(Value::String(v)) if !v.is_empty())
    {
        return Ok(Some(crate::validation::invalid(
            "Rule value must be an array for in/nin operators",
        )));
    }
    Ok(None)
}

async fn batch(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(map) = object_body(parts, body) else {
        return Ok(None);
    };
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    if parts.headers.contains_key(header::COOKIE)
        || parts.uri.query().is_some()
        || crate::admin::admin_user(state, &parts.headers)
            .await
            .is_none()
    {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    let live: Option<bool> = sqlx::query_scalar(
        "select deleted_at is null from shipping_option where id = $1 for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((create, delete)) = batch_body(&map) else {
        if live == Some(true) {
            return batch_refusal(&mut tx, &map).await;
        }
        return Ok(None);
    };
    if live.is_none()
        && delete.is_none()
        && let Some(r) = &create
    {
        // An option with no row: the rule's insert breaks the foreign key (rolled back).
        let attempt = insert_rule(&mut tx, id, r, super::writes::now()).await;
        return Ok(attempt
            .err()
            .and_then(|err| crate::inventory_depth::db_error(&err)));
    }
    if live != Some(true) {
        return Ok(None);
    }
    let mut published = Published::new();
    let mut created = Vec::new();
    if let Some(r) = &create {
        let rule_id = insert_rule(&mut tx, id, r, super::writes::now()).await?;
        published.module(
            "fulfillment.shipping-option-rule.created",
            (MODULE, "shipping_option_rule", "created"),
            &rule_id,
        );
        created.push(json!({ "id": rule_id, "attribute": r.attribute, "operator": r.operator }));
    }
    if let Some(ids) = &delete {
        let gone: Vec<String> = sqlx::query_scalar(
            "delete from shipping_option_rule where id = any($1) and deleted_at is null \
             returning id",
        )
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?;
        if gone.is_empty() && create.is_none() {
            // Ids no rule has (not even a deleted one): the module deletes and publishes
            // nothing; the answer names the ids all the same.
            let any: bool = sqlx::query_scalar(
                "select exists(select 1 from shipping_option_rule where id = any($1))",
            )
            .bind(ids)
            .fetch_one(&mut *tx)
            .await?;
            if any {
                return Ok(None);
            }
            drop(tx);
            return Ok(Some(medusa_http::json(
                StatusCode::OK,
                &json!({
                    "created": [],
                    "updated": [],
                    "deleted": { "ids": ids, "object": "shipping_option_rule", "deleted": true }
                }),
            )));
        }
        if gone.len() != ids.len() {
            return Ok(None);
        }
        for rule_id in ids {
            published.module(
                "fulfillment.shipping-option-rule.deleted",
                (MODULE, "shipping_option_rule", "deleted"),
                rule_id,
            );
        }
    }
    tx.commit().await?;
    published
        .publish(events, &format!("rules of shipping option {id}"))
        .await;
    let ids = match delete {
        Some(ids) => json!(ids),
        None => json!({ "__type": "Symbol(WorkflowWorkflowData)" }),
    };
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({
            "created": created,
            "updated": [],
            "deleted": { "ids": ids, "object": "shipping_option_rule", "deleted": true }
        }),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_as_medusa_validates_them() {
        assert!(rule(&json!({"attribute": "a", "operator": "eq", "value": "true"})).is_some());
        assert!(rule(&json!({"attribute": "a", "operator": "in", "value": ["x"]})).is_some());
        assert!(rule(&json!({"attribute": "a", "operator": "in", "value": "x"})).is_none());
        assert!(rule(&json!({"attribute": "a", "operator": "eq", "value": ["x"]})).is_none());
        assert!(rule(&json!({"attribute": "a", "operator": "eq", "value": ""})).is_none());
        assert!(rule(&json!({"attribute": "a", "operator": "like", "value": "x"})).is_none());
        assert!(rule(&json!({"attribute": "a", "operator": "eq", "value": "x", "id": "y"})).is_none());
    }

    #[test]
    fn option_bodies() {
        let b = json!({"name": "n", "service_zone_id": "z", "shipping_profile_id": "p",
                       "provider_id": "manual_manual", "price_type": "flat",
                       "type": {"label": "L", "code": "c"},
                       "prices": [{"currency_code": "eur", "amount": 12.5}]});
        let o = option_body(b.as_object().unwrap()).unwrap();
        assert_eq!(o.prices, vec![("eur".to_owned(), "12.5".to_owned())]);
        let mut both = b.clone();
        both["type_id"] = json!("t");
        assert!(option_body(both.as_object().unwrap()).is_none());
        let mut region = b.clone();
        region["prices"] = json!([{"region_id": "r", "amount": 1}]);
        assert!(option_body(region.as_object().unwrap()).is_none());
        let mut calc = b.clone();
        calc["price_type"] = json!("calculated");
        assert!(option_body(calc.as_object().unwrap()).is_none());
        let mut twice = b.clone();
        twice["prices"] = json!([{"currency_code": "eur", "amount": 1},
                                 {"currency_code": "eur", "amount": 2}]);
        assert!(option_body(twice.as_object().unwrap()).is_none());
    }

    #[test]
    fn batch_bodies() {
        let b = json!({"create": [{"attribute": "a", "operator": "eq", "value": "x"}]});
        assert!(batch_body(b.as_object().unwrap()).is_some());
        let b = json!({"delete": []});
        assert!(batch_body(b.as_object().unwrap()).is_none());
        let b = json!({"update": []});
        assert!(batch_body(b.as_object().unwrap()).is_none());
    }
}
