//! The answers of the pricing writes that end before any write: the not found of a campaign,
//! promotion or price list the route or its workflow reads first, the module's refusals of a
//! promotion rules batch, the route's own refusal of `POST /admin/price-lists/:id/products`, and
//! a rules batch with nothing to do. Notes: `rust/research/pricing-depth.md`.
//!
//! Each one runs only on a request Medusa's validators surely pass (the generated zod schemas of
//! [`crate::validation`] say `Valid` for the body and the query, not merely "not refused"), so
//! the answer is the one Medusa gives after its middlewares. When a workflow runs branches in
//! parallel (`parallelize`), an answer is given only when every branch that can fail fails with
//! the same error, and no branch can write before another fails (a failed rules batch makes the
//! delete branch's compensation re-add the promotion's rules of that type, so its refusals are
//! answered only for a promotion with no rule of that type). Anything else returns `None` and the
//! route goes on as before (its own port, or Medusa).

use super::Published;
use crate::{
    Shared,
    events::Events,
    medusa_http,
    validation::{self, Object, Outcome, schemas},
};
use axum::{http::request::Parts, response::Response};
use serde_json::{Map, Value, json};

type Answer = Result<Option<Response>, sqlx::Error>;

/// Whether Medusa's `validateAndTransformBody(schema)` and `validateAndTransformQuery(query)`
/// surely pass this request (the query, when the route validates none, must be absent).
pub(crate) fn passes(
    parts: &Parts,
    body: &Map<String, Value>,
    schema: &'static Object,
    query: Option<&'static Object>,
) -> bool {
    if !matches!(validation::check(body, schema), Outcome::Valid) {
        return false;
    }
    match query {
        Some(q) => matches!(
            validation::check_query(parts.uri.query(), q),
            Outcome::Valid
        ),
        None => parts.uri.query().is_none(),
    }
}

/// The admin check and event bus every pricing write needs, and the JSON object body.
fn prepared<'a>(
    state: &'a Shared,
    parts: &Parts,
    body: &[u8],
) -> Option<(&'a Events, Map<String, Value>)> {
    let events = super::writable(state, parts)?;
    Some((events, super::object_body(&parts.headers, body)?))
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn list_len(v: Option<&Value>) -> usize {
    v.and_then(Value::as_array).map_or(0, Vec::len)
}

// ---------------------------------------------------------------------------------------------
// Campaigns
// ---------------------------------------------------------------------------------------------

async fn campaign_live(db: &sqlx::PgPool, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from promotion_campaign where id = $1 and deleted_at is null)",
    )
    .bind(id)
    .fetch_one(db)
    .await
}

/// `POST /admin/campaigns/:id`: the route's `refetchCampaign(id, ["id"])` before the workflow,
/// `404 Campaign with id "<id>" not found` for a campaign that is not live.
pub(crate) async fn campaign_update(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Answer {
    let Some((_, body)) = prepared(state, parts, body) else {
        return Ok(None);
    };
    let body = &body;
    if !passes(
        parts,
        body,
        &schemas::CAMPAIGN_UPDATE,
        Some(&schemas::Q_CAMPAIGN),
    ) || campaign_live(&state.db, id).await?
    {
        return Ok(None);
    }
    Ok(Some(medusa_http::not_found(format!(
        "Campaign with id \"{id}\" not found"
    ))))
}

/// `POST /admin/campaigns/:id/promotions`: the add and remove steps run in parallel, and each,
/// given ids, first retrieves the campaign (`Campaign with id: <id> was not found`), so with
/// any id in `add` or `remove` an unknown campaign is that one 404 (with both lists empty
/// nothing is read and Medusa answers 200).
pub(crate) async fn campaign_promotions(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Answer {
    let Some((_, body)) = prepared(state, parts, body) else {
        return Ok(None);
    };
    let body = &body;
    if !passes(parts, body, &schemas::LINK, Some(&schemas::Q_CAMPAIGN))
        || list_len(body.get("add")) + list_len(body.get("remove")) == 0
        || campaign_live(&state.db, id).await?
    {
        return Ok(None);
    }
    Ok(Some(medusa_http::not_found(format!(
        "Campaign with id: {id} was not found"
    ))))
}

// ---------------------------------------------------------------------------------------------
// Promotions
// ---------------------------------------------------------------------------------------------

/// `POST /admin/promotions/:id`: `updatePromotionsWorkflow` opens with `useRemoteQueryStep`
/// (`throw_if_key_not_found`): `404 Promotion id not found: <id>` for a promotion not live.
pub(crate) async fn promotion_update(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Answer {
    let Some((_, body)) = prepared(state, parts, body) else {
        return Ok(None);
    };
    let body = &body;
    if !passes(
        parts,
        body,
        &schemas::PROMOTION_UPDATE,
        Some(&schemas::Q_PROMOTION),
    ) {
        return Ok(None);
    }
    let live: bool = sqlx::query_scalar(
        "select exists(select 1 from promotion where id = $1 and deleted_at is null)",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    if live {
        return Ok(None);
    }
    Ok(Some(medusa_http::not_found(format!(
        "Promotion id not found: {id}"
    ))))
}

/// The promotion a rules batch works on: its type, its application method and how many live
/// rules of the batch's type it has.
type BatchOwner = (String, Option<String>, i64);

/// `POST /admin/promotions/:id/{rules,target-rules,buy-rules}/batch` before any write
/// (`rule_type`: `rules`, `target_rules` or `buy_rules`), for a body without `update` (the update
/// branch fails with its own error, in a race with the others):
///
/// - a promotion not live: the create and delete branches both retrieve it first,
///   `404 Promotion with id: <id> was not found`;
/// - nothing to create, update or delete on a live promotion (with its application method for
///   target and buy rules): `promotion.rules_updated` with empty lists and an empty answer;
/// - buy rules on a standard promotion (`Can't add buy rules to a standard promotion`) and
///   rules with an empty `attribute` (`validatePromotionRuleAttributes`: one
///   `rules[].attribute is a required field` per rule, joined by `, `), with `delete` empty and
///   no rule of that type to re-add.
pub(crate) async fn rules_batch(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
    rule_type: &'static str,
) -> Answer {
    let Some((events, body)) = prepared(state, parts, body) else {
        return Ok(None);
    };
    let body = &body;
    if !passes(
        parts,
        body,
        &schemas::PROMOTION_RULES_BATCH,
        Some(&schemas::Q_PROMOTION_RULE),
    ) || parts.uri.query().is_some()
        || list_len(body.get("update")) > 0
    {
        return Ok(None);
    }
    let pivot = match rule_type {
        "rules" => {
            "select count(*) from promotion_promotion_rule x join promotion_rule r \
               on r.id = x.promotion_rule_id and r.deleted_at is null \
             where x.promotion_id = p.id"
        }
        "target_rules" => {
            "select count(*) from application_method_target_rules x join promotion_rule r \
               on r.id = x.promotion_rule_id and r.deleted_at is null \
             where x.application_method_id = m.id"
        }
        _ => {
            "select count(*) from application_method_buy_rules x join promotion_rule r \
               on r.id = x.promotion_rule_id and r.deleted_at is null \
             where x.application_method_id = m.id"
        }
    };
    let owner: Option<BatchOwner> = sqlx::query_as(&format!(
        "select p.type::text, m.id, ({pivot}) from promotion p \
         left join promotion_application_method m on m.promotion_id = p.id \
           and m.deleted_at is null \
         where p.id = $1 and p.deleted_at is null"
    ))
    .bind(id)
    .fetch_optional(&state.db)
    .await?;
    let Some((kind, method, existing)) = owner else {
        return Ok(Some(medusa_http::not_found(format!(
            "Promotion with id: {id} was not found"
        ))));
    };
    if rule_type != "rules" && method.is_none() {
        return Ok(None);
    }
    let create = body
        .get("create")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let delete = list_len(body.get("delete"));

    if create.is_empty() && delete == 0 {
        let mut published = Published::new();
        published.workflow(
            "promotion.rules_updated",
            json!({
                "id": id,
                "rule_type": rule_type,
                "created": [],
                "updated": [],
                "deleted": [],
            }),
        );
        published.emit(events, "empty promotion rules batch").await;
        return Ok(Some(medusa_http::json(
            axum::http::StatusCode::OK,
            &json!({
                "created": [],
                "updated": [],
                "deleted": { "ids": [], "object": "promotion-rule", "deleted": true },
            }),
        )));
    }
    if create.is_empty() || delete > 0 || existing > 0 {
        return Ok(None);
    }
    if rule_type == "buy_rules" && kind == "standard" {
        return Ok(Some(validation::invalid(
            "Can't add buy rules to a standard promotion",
        )));
    }
    let empty = create
        .iter()
        .filter(|r| r.get("attribute").and_then(Value::as_str) == Some(""))
        .count();
    if empty == 0 {
        return Ok(None);
    }
    let message = vec!["rules[].attribute is a required field"; empty].join(", ");
    Ok(Some(validation::invalid(&message)))
}

/// `POST /admin/promotions` with a percentage out of `(0, 100]`: `createPromotions_`'s first
/// check of the application method (`validateApplicationMethodAttributes`), before anything is
/// flushed. Answered for a body the create port would take with any other value (a standard
/// promotion, no campaign, no rules) and a code no live promotion has (with a taken code, which
/// error wins depends on when the ORM flushes).
pub(crate) async fn promotion_create(state: &Shared, parts: &Parts, body: &[u8]) -> Answer {
    let Some((_, body)) = prepared(state, parts, body) else {
        return Ok(None);
    };
    if !passes(
        parts,
        &body,
        &schemas::PROMOTION_CREATE,
        Some(&schemas::Q_PROMOTION),
    ) {
        return Ok(None);
    }
    let Some(method) = body.get("application_method").and_then(Value::as_object) else {
        return Ok(None);
    };
    let out_of_range = method.get("type").and_then(Value::as_str) == Some("percentage")
        && method
            .get("value")
            .and_then(Value::as_i64)
            .is_some_and(|v| !(1..=100).contains(&v));
    if !out_of_range {
        return Ok(None);
    }
    let mut fixed = body.clone();
    if let Some(Value::Object(m)) = fixed.get_mut("application_method") {
        m.insert("value".into(), json!(50));
    }
    let Some(code) = body.get("code").and_then(Value::as_str) else {
        return Ok(None);
    };
    if super::promotions::new_promotion(&fixed).is_none() {
        return Ok(None);
    }
    let taken: bool = sqlx::query_scalar(
        "select exists(select 1 from promotion where code = $1 and deleted_at is null)",
    )
    .bind(code)
    .fetch_one(&state.db)
    .await?;
    if taken {
        return Ok(None);
    }
    Ok(Some(validation::invalid(
        "Application Method value should be a percentage number between 0 and 100",
    )))
}

// ---------------------------------------------------------------------------------------------
// Price lists
// ---------------------------------------------------------------------------------------------

async fn price_list_live(db: &sqlx::PgPool, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from price_list where id = $1 and deleted_at is null)",
    )
    .bind(id)
    .fetch_one(db)
    .await
}

fn price_lists_not_found(id: &str) -> Response {
    medusa_http::not_found(format!("Price lists with id: {id} was not found"))
}

/// `POST /admin/price-lists/:id`: `updatePriceListsWorkflow` opens with `validatePriceListsStep`,
/// `404 Price lists with id: <id> was not found` for a list not live.
pub(crate) async fn price_list_update(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Answer {
    let Some((_, body)) = prepared(state, parts, body) else {
        return Ok(None);
    };
    let body = &body;
    if !passes(
        parts,
        body,
        &schemas::PRICE_LIST_UPDATE,
        Some(&schemas::Q_PRICE_LIST),
    ) || price_list_live(&state.db, id).await?
    {
        return Ok(None);
    }
    Ok(Some(price_lists_not_found(id)))
}

/// `POST /admin/price-lists/:id/prices/batch` on a list not live: the create and update branches
/// both run `validatePriceListsStep` (their input always names the list, even with no prices),
/// in parallel with `validateVariantPriceLinksStep` (answered only when every variant named has
/// a price set, so that step cannot fail first) and with the delete branch (answered only when no
/// id in `delete` is a live price, so it removes nothing).
pub(crate) async fn prices_batch(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some((_, body)) = prepared(state, parts, body) else {
        return Ok(None);
    };
    let body = &body;
    if !passes(
        parts,
        body,
        &schemas::PRICE_LIST_PRICES_BATCH,
        Some(&schemas::Q_PRICE_LIST_PRICE),
    ) || price_list_live(&state.db, id).await?
    {
        return Ok(None);
    }
    let variants: Vec<String> = ["create", "update"]
        .iter()
        .flat_map(|k| {
            body.get(*k)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|p| p.get("variant_id")?.as_str().map(str::to_owned))
        })
        .collect();
    let deletes = strings(body.get("delete"));
    let (unlinked, live_prices): (i64, i64) = sqlx::query_as(
        "select (select count(*) from unnest($1::text[]) v(id) where not exists ( \
                   select 1 from product_variant_price_set l \
                   where l.variant_id = v.id and l.deleted_at is null)), \
                (select count(*) from price where id = any($2) and deleted_at is null)",
    )
    .bind(&variants)
    .bind(&deletes)
    .fetch_one(&state.db)
    .await?;
    if unlinked > 0 || live_prices > 0 {
        return Ok(None);
    }
    Ok(Some(price_lists_not_found(id)))
}

/// `POST /admin/price-lists/:id/products`: the route's own `400 No product ids passed to remove
/// from price list` for an empty or missing `remove` (before anything is read), and, for a list
/// not live, the batch workflow's 404 (its delete list is then empty: the prices are looked up
/// by the list's id).
pub(crate) async fn products(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some((_, body)) = prepared(state, parts, body) else {
        return Ok(None);
    };
    let body = &body;
    if !passes(
        parts,
        body,
        &schemas::PRICE_LIST_PRODUCTS,
        Some(&schemas::Q_PRICE_LIST),
    ) {
        return Ok(None);
    }
    if list_len(body.get("remove")) == 0 {
        return Ok(Some(validation::invalid(
            "No product ids passed to remove from price list",
        )));
    }
    if price_list_live(&state.db, id).await? {
        return Ok(None);
    }
    Ok(Some(price_lists_not_found(id)))
}
