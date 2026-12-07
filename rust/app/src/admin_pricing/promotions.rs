//! `POST /admin/promotions`, `POST` and `DELETE /admin/promotions/:id`:
//! `createPromotionsWorkflow`, `updatePromotionsWorkflow` (with `updatePromotionsStatusWorkflow`)
//! and `deletePromotionsWorkflow` (`@medusajs/core-flows/promotion`) on the promotion module's
//! `createPromotions`, `updatePromotions` and `softDeletePromotions`.
//!
//! - Create: a standard promotion and its application method, after the module's checks
//!   (`validateApplicationMethodAttributes`): a percentage between 0 (excluded) and 100, an
//!   allocation for items and shipping methods, `max_quantity` with `each` and `once` and never
//!   with `across`, no `once` on the order, the default target selection strategy. Events: the
//!   module's `promotion.promotion.created` and `promotion.application-method.created`, then the
//!   workflow's `promotion.created` with `{ id }` (`emitEventStep` publishes one event per item of
//!   its list). A `description` on the application method is dropped (no such column). The answer is `refetchPromotion` with the
//!   request's `fields`. A code another live promotion has is the unique index's 400; a
//!   percentage out of range, the module's ([`super::pricing_depth::promotion_create`]).
//! - Update: the promotion's own columns and its application method's `value`. The workflow
//!   writes the body without `status` first, then, when `status` changes, runs
//!   `updatePromotionsStatusWorkflow` with it: two writes of the row. The ORM writes a row only
//!   when a value changes (then `updated_at` too), each write followed by its module event;
//!   `promotion.updated` always closes. A missing id is the workflow's error (left to Medusa).
//! - Delete: the promotion soft-deleted (its application method stays: the model's cascade does
//!   not reach it, as recorded), whether the id exists or not; `promotion.deleted` with `{ id }`; the answer is
//!   `{ id, object: "promotion", deleted: true }`.
//!
//! Left to Medusa: buy-get promotions, rules, target and buy rules, a campaign (by id or inline),
//! fractional amounts, quantities for buy-get, another target selection strategy, `type` on an
//! update, an update of the application
//! method other than its `value`, `metadata` on an update of a promotion that has some (merged or
//! replaced: not checked), and every error of the validators, the workflows and the module.

use super::{Published, metadata, now, nullable_text, object_body, raw, text, whole, writable};
use crate::admin_customers::{PROMOTIONS, retrieve_by_id, retrieve_node};
use crate::{Shared, auth_routes, store::reply};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create promotion",
        |state, parts, body| async move { create_promotion(&state, &parts, &body).await },
    )
    .await
}

/// `/admin/promotions/:id`: the read in [`crate::admin_customers`], the update and the deletion
/// here, every other method forwarded.
pub async fn promotion(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        match multi_valued_rules(&state.db, &id).await {
            Ok(false) => {
                return crate::admin_customers::promotion(State(state), Path(id), req).await;
            }
            _ => return state.upstream.forward(req).await,
        }
    }
    if method == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "update promotion",
            |state, parts, body| async move { update_promotion(&state, &parts, &body, &id).await },
        )
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(
            state,
            req,
            "delete promotion",
            |state, parts, body| async move { delete_promotion(&state, &parts, &body, &id).await },
        )
        .await;
    }
    state.upstream.forward(req).await
}

/// Whether a target or buy rule of the promotion holds more than one value row. Medusa loads
/// those rules with one joined statement and keeps its values in the order Postgres returns the
/// rows (see `promotion_rules::joined_order`), which the generic reader does not follow: such a
/// promotion is read, and updated, by Medusa.
pub(crate) async fn multi_valued_rules(db: &sqlx::PgPool, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from promotion_application_method m \
           join (select application_method_id, promotion_rule_id from application_method_target_rules \
                 union all select application_method_id, promotion_rule_id from application_method_buy_rules) r \
             on r.application_method_id = m.id \
           join promotion_rule_value v on v.promotion_rule_id = r.promotion_rule_id \
           where m.promotion_id = $1 group by r.promotion_rule_id having count(*) > 1)",
    )
    .bind(id)
    .fetch_one(db)
    .await
}

const STATUSES: [&str; 3] = ["draft", "active", "inactive"];

fn status(v: &Value) -> Option<&'static str> {
    let s = v.as_str()?;
    STATUSES.into_iter().find(|x| *x == s)
}

/// A new application method, as `AdminCreateApplicationMethod` and the module's checks take it.
struct Method_ {
    kind: &'static str,
    target_type: &'static str,
    allocation: Option<&'static str>,
    value: i64,
    currency_code: Option<String>,
    max_quantity: Option<i64>,
}

fn application_method(v: &Value) -> Option<Method_> {
    let m = v.as_object()?;
    let mut kind = None;
    let mut target_type = None;
    let mut allocation = None;
    let mut value = None;
    let mut currency_code = None;
    let mut max_quantity = None;
    for (key, v) in m {
        match key.as_str() {
            "type" => {
                kind = ["fixed", "percentage"]
                    .into_iter()
                    .find(|x| Some(*x) == v.as_str())
            }
            "target_type" => {
                target_type = ["order", "items", "shipping_methods"]
                    .into_iter()
                    .find(|x| Some(*x) == v.as_str())
            }
            "allocation" => {
                allocation = Some(
                    ["each", "across", "once"]
                        .into_iter()
                        .find(|x| Some(*x) == v.as_str())?,
                )
            }
            "value" => value = Some(whole(v)?),
            "currency_code" => currency_code = nullable_text(v)?,
            "max_quantity" => max_quantity = if v.is_null() { None } else { Some(whole(v)?) },
            "target_rules" | "buy_rules" => {
                if !v.as_array()?.is_empty() {
                    return None;
                }
            }
            "apply_to_quantity" | "buy_rules_min_quantity" => {
                if !v.is_null() {
                    return None;
                }
            }
            // Not a column of the model: the ORM drops it.
            "description" => {
                nullable_text(v)?;
            }
            "target_selection_strategy" => {
                if v.as_str()? != "most_expensive_first" {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let method = Method_ {
        kind: kind?,
        target_type: target_type?,
        allocation,
        value: value?,
        currency_code,
        max_quantity,
    };
    valid_method(&method).then_some(method)
}

/// `validateApplicationMethodAttributes` for a standard promotion: true when it passes.
fn valid_method(m: &Method_) -> bool {
    let percentage_ok = m.kind != "percentage" || (m.value > 0 && m.value <= 100);
    let across_ok = !(m.allocation == Some("across") && m.max_quantity.is_some());
    let allocated = m.target_type == "order" || m.allocation.is_some();
    let quantity_ok = !matches!(m.allocation, Some("each" | "once")) || m.max_quantity.is_some();
    let once_ok = !(m.allocation == Some("once") && m.target_type == "order");
    percentage_ok && across_ok && allocated && quantity_ok && once_ok
}

/// The promotion columns a create body sets.
pub(super) struct NewPromotion {
    code: String,
    is_automatic: bool,
    is_tax_inclusive: bool,
    status: &'static str,
    limit: Option<i64>,
    metadata: Option<Map<String, Value>>,
    method: Method_,
}

pub(super) fn new_promotion(body: &Map<String, Value>) -> Option<NewPromotion> {
    let mut code = None;
    let mut kind_ok = false;
    let mut is_automatic = false;
    let mut is_tax_inclusive = false;
    let mut st = "draft";
    let mut limit = None;
    let mut meta = None;
    let mut method = None;
    for (key, v) in body {
        match key.as_str() {
            "code" => code = Some(text(v)?),
            "type" => kind_ok = v.as_str()? == "standard",
            "is_automatic" => is_automatic = v.as_bool()?,
            "is_tax_inclusive" => is_tax_inclusive = v.as_bool()?,
            "status" => st = status(v)?,
            "limit" => limit = positive_limit(v)?,
            "metadata" => meta = nullable_metadata(v)?,
            "application_method" => method = Some(application_method(v)?),
            "campaign_id" => {
                if !v.is_null() {
                    return None;
                }
            }
            "rules" => {
                if !v.as_array()?.is_empty() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    // Automatic promotions cannot have a usage limit (the schema's refinement).
    if !kind_ok || (is_automatic && limit.is_some()) {
        return None;
    }
    Some(NewPromotion {
        code: code?,
        is_automatic,
        is_tax_inclusive,
        status: st,
        limit,
        metadata: meta,
        method: method?,
    })
}

/// `z.number().int().min(1).nullable()`.
fn positive_limit(v: &Value) -> Option<Option<i64>> {
    if v.is_null() {
        return Some(None);
    }
    let n = whole(v)?;
    (n >= 1).then_some(Some(n))
}

fn nullable_metadata(v: &Value) -> Option<Option<Map<String, Value>>> {
    if v.is_null() {
        return Some(None);
    }
    metadata(v).map(Some)
}

async fn create_promotion(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    if let Some(answer) = super::pricing_depth::promotion_create(state, parts, body).await? {
        return Ok(Some(answer));
    }
    let (Some(node), Some(new)) = (
        retrieve_node(parts.uri.query(), &PROMOTIONS),
        object_body(&parts.headers, body).and_then(|b| new_promotion(&b)),
    ) else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    let taken: bool = sqlx::query_scalar(
        "select exists(select 1 from promotion where code = $1 and deleted_at is null)",
    )
    .bind(&new.code)
    .fetch_one(&mut *tx)
    .await?;
    if taken {
        // The unique index on live codes, as the ORM's error mapper words it (the application
        // method, valid here, is checked before the promotion is flushed).
        return Ok(Some(crate::validation::invalid(&format!(
            "Promotion with code: {}, already exists.",
            new.code
        ))));
    }
    let id = crate::store::new_id("promo");
    let method_id = crate::store::new_id("proappmet");
    let at = now();
    sqlx::query(
        "insert into promotion (id, code, campaign_id, is_automatic, type, created_at, updated_at, \
           status, is_tax_inclusive, \"limit\", used, metadata) \
         values ($1, $2, null, $3, 'standard', $4, $4, $5, $6, $7, 0, $8)",
    )
    .bind(&id)
    .bind(&new.code)
    .bind(new.is_automatic)
    .bind(at)
    .bind(new.status)
    .bind(new.is_tax_inclusive)
    .bind(new.limit.map(|l| l as i32))
    .bind(new.metadata.map(Value::Object))
    .execute(&mut *tx)
    .await?;
    let m = &new.method;
    sqlx::query(
        "insert into promotion_application_method (id, value, raw_value, max_quantity, \
           apply_to_quantity, buy_rules_min_quantity, type, target_type, allocation, promotion_id, \
           created_at, updated_at, currency_code, target_selection_strategy) \
         values ($1, $2::numeric, $3, $4, null, null, $5, $6, $7, $8, $9, $9, $10, \
           'most_expensive_first')",
    )
    .bind(&method_id)
    .bind(m.value.to_string())
    .bind(raw(m.value))
    .bind(m.max_quantity.map(|q| q as i32))
    .bind(m.kind)
    .bind(m.target_type)
    .bind(m.allocation)
    .bind(&id)
    .bind(at)
    .bind(&m.currency_code)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "promotion.promotion.created",
        "promotion",
        "promotion",
        "created",
        &id,
    );
    published.module(
        "promotion.application-method.created",
        "promotion",
        "application_method",
        "created",
        &method_id,
    );
    published.workflow("promotion.created", json!({ "id": id }));
    published.emit(events, "promotion created").await;
    answer(state, parts, &id, &node).await
}

/// The promotion read again with the request's fields (`refetchPromotion`). The write is done:
/// when the reader declines, Medusa's own read of it answers.
async fn answer(
    state: &Shared,
    parts: &Parts,
    id: &str,
    node: &crate::fields::Node,
) -> Result<Option<Response>, sqlx::Error> {
    Ok(Some(
        match retrieve_by_id(&state.db, &PROMOTIONS, id, node).await? {
            Some(res) => res,
            None => super::medusa_read(state, parts, &format!("/admin/promotions/{id}")).await,
        },
    ))
}

/// What an update body changes.
#[derive(Default)]
struct Changes {
    code: Option<String>,
    is_automatic: Option<bool>,
    is_tax_inclusive: Option<bool>,
    status: Option<&'static str>,
    limit: Option<Option<i64>>,
    metadata: Option<Option<Map<String, Value>>>,
    value: Option<i64>,
}

fn changes(body: &Map<String, Value>) -> Option<Changes> {
    let mut c = Changes::default();
    for (key, v) in body {
        match key.as_str() {
            "code" => c.code = Some(text(v)?),
            "is_automatic" => c.is_automatic = Some(v.as_bool()?),
            "is_tax_inclusive" => c.is_tax_inclusive = Some(v.as_bool()?),
            "status" => c.status = Some(status(v)?),
            "limit" => c.limit = Some(positive_limit(v)?),
            "metadata" => c.metadata = Some(nullable_metadata(v)?),
            "application_method" => {
                let m = v.as_object()?;
                if m.len() != 1 {
                    return None;
                }
                c.value = Some(whole(m.get("value")?)?);
            }
            _ => return None,
        }
    }
    if c.is_automatic == Some(true) && matches!(c.limit, Some(Some(_))) {
        return None;
    }
    Some(c)
}

type PromotionRow = (
    String,
    bool,
    bool,
    String,
    String,
    Option<i32>,
    i32,
    Option<Value>,
    Option<String>,
);

/// id, type, value, allocation, max_quantity, target_type.
type MethodRow = (String, String, String, Option<String>, Option<i32>, String);

async fn update_promotion(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if let Some(answer) = super::pricing_depth::promotion_update(state, parts, body, id).await? {
        return Ok(Some(answer));
    }
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    let (Some(node), Some(c)) = (
        retrieve_node(parts.uri.query(), &PROMOTIONS),
        object_body(&parts.headers, body).and_then(|b| changes(&b)),
    ) else {
        return Ok(None);
    };
    if multi_valued_rules(&state.db, id).await? {
        return Ok(None);
    }

    let mut tx = state.db.begin().await?;
    let found: Option<PromotionRow> = sqlx::query_as(
        "select code, is_automatic, is_tax_inclusive, type, status, \"limit\", used, metadata, \
           campaign_id from promotion where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((code, automatic, tax_inclusive, kind, current_status, limit, used, meta, campaign)) =
        found
    else {
        return Ok(None);
    };
    // Only standard promotions without a campaign; metadata over metadata is left to Medusa.
    if kind != "standard" || campaign.is_some() || (c.metadata.is_some() && meta.is_some()) {
        return Ok(None);
    }
    // `Promotion limit (x) cannot be less than current usage (y)`.
    if let Some(Some(l)) = c.limit
        && l < i64::from(used)
    {
        return Ok(None);
    }
    if let Some(new) = &c.code
        && *new != code
    {
        let taken: bool = sqlx::query_scalar(
            "select exists(select 1 from promotion where code = $1 and deleted_at is null \
             and id <> $2)",
        )
        .bind(new)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if taken {
            return Ok(None);
        }
    }
    let method: Option<MethodRow> = sqlx::query_as(
        "select id, type, value::text, allocation, max_quantity, target_type \
             from promotion_application_method where promotion_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let at = now();
    let mut published = Published::new();

    // The first `updatePromotionsStep`: the body without `status`.
    let new_meta = c.metadata.clone().map(|m| m.map(Value::Object));
    let changed = c.code.as_ref().is_some_and(|v| *v != code)
        || c.is_automatic.is_some_and(|v| v != automatic)
        || c.is_tax_inclusive.is_some_and(|v| v != tax_inclusive)
        || c.limit.is_some_and(|v| v.map(|l| l as i32) != limit)
        || new_meta.as_ref().is_some_and(|v| *v != meta);
    if changed {
        sqlx::query(
            "update promotion set code = $2, is_automatic = $3, is_tax_inclusive = $4, \
               \"limit\" = $5, metadata = $6, updated_at = $7 where id = $1",
        )
        .bind(id)
        .bind(c.code.clone().unwrap_or(code))
        .bind(c.is_automatic.unwrap_or(automatic))
        .bind(c.is_tax_inclusive.unwrap_or(tax_inclusive))
        .bind(c.limit.map_or(limit, |l| l.map(|l| l as i32)))
        .bind(new_meta.unwrap_or(meta))
        .bind(at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "promotion.promotion.updated",
            "promotion",
            "promotion",
            "updated",
            id,
        );
    }
    if let Some(value) = c.value {
        // No application method: the module skips it. Otherwise it checks the method again.
        let Some((method_id, method_kind, current, allocation, max_quantity, target_type)) = method
        else {
            return Ok(None);
        };
        let check = Method_ {
            kind: if method_kind == "percentage" {
                "percentage"
            } else {
                "fixed"
            },
            target_type: match target_type.as_str() {
                "order" => "order",
                "items" => "items",
                _ => "shipping_methods",
            },
            allocation: match allocation.as_deref() {
                Some("each") => Some("each"),
                Some("across") => Some("across"),
                Some("once") => Some("once"),
                _ => None,
            },
            value,
            currency_code: None,
            max_quantity: max_quantity.map(i64::from),
        };
        if !valid_method(&check) {
            return Ok(None);
        }
        if crate::decimal::Dec::parse(&current) != crate::decimal::Dec::parse(&value.to_string()) {
            sqlx::query(
                "update promotion_application_method set value = $2::numeric, raw_value = $3, \
                   updated_at = $4 where id = $1",
            )
            .bind(&method_id)
            .bind(value.to_string())
            .bind(raw(value))
            .bind(at)
            .execute(&mut *tx)
            .await?;
            published.module(
                "promotion.application-method.updated",
                "promotion",
                "application_method",
                "updated",
                &method_id,
            );
        }
    }
    // `updatePromotionsStatusWorkflow`, when the status changes.
    if let Some(st) = c.status
        && st != current_status
    {
        sqlx::query("update promotion set status = $2, updated_at = $3 where id = $1")
            .bind(id)
            .bind(st)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        published.module(
            "promotion.promotion.updated",
            "promotion",
            "promotion",
            "updated",
            id,
        );
    }
    tx.commit().await?;
    published.workflow("promotion.updated", json!({ "id": id }));
    published.emit(events, "promotion updated").await;
    answer(state, parts, id, &node).await
}

async fn delete_promotion(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    if parts.uri.query().is_some() || !body.is_empty() || !crate::store::is_id(id) {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    let at = now();
    let deleted: Vec<String> = sqlx::query_scalar(
        "update promotion set deleted_at = $2, updated_at = $2 \
         where id = $1 and deleted_at is null returning id",
    )
    .bind(id)
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    let mut published = Published::new();
    if !deleted.is_empty() {
        published.module(
            "promotion.promotion.deleted",
            "promotion",
            "promotion",
            "deleted",
            id,
        );
    }
    tx.commit().await?;
    published.workflow("promotion.deleted", json!({ "id": id }));
    published.emit(events, "promotion deleted").await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "promotion", "deleted": true }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn method(v: Value) -> Option<Method_> {
        application_method(&v)
    }

    #[test]
    fn application_method_checks() {
        assert!(method(json!({"type": "percentage", "target_type": "items", "allocation": "across", "value": 12})).is_some());
        assert!(method(json!({"type": "percentage", "target_type": "items", "allocation": "across", "value": 150})).is_none());
        assert!(
            method(json!({"type": "percentage", "target_type": "items", "value": 10})).is_none(),
            "no allocation"
        );
        assert!(method(json!({"type": "fixed", "target_type": "order", "value": 7})).is_some());
        assert!(
            method(
                json!({"type": "fixed", "target_type": "items", "allocation": "each", "value": 3})
            )
            .is_none(),
            "each without max_quantity"
        );
        assert!(method(json!({"type": "fixed", "target_type": "items", "allocation": "across", "value": 3, "max_quantity": 1})).is_none());
        assert!(method(json!({"type": "fixed", "target_type": "order", "allocation": "once", "value": 3, "max_quantity": 1})).is_none());
        assert!(method(json!({"type": "fixed", "target_type": "order", "value": 7.5})).is_none());
        assert!(
            method(
                json!({"type": "fixed", "target_type": "order", "value": 7, "target_rules": [{}]})
            )
            .is_none()
        );
    }

    #[test]
    fn create_body() {
        let ok = json!({"code": "A", "type": "standard", "application_method": {"type": "fixed", "target_type": "order", "value": 7}});
        assert!(new_promotion(ok.as_object().unwrap()).is_some());
        let buyget = json!({"code": "A", "type": "buyget", "application_method": {"type": "fixed", "target_type": "order", "value": 7}});
        assert!(new_promotion(buyget.as_object().unwrap()).is_none());
        let auto_limit = json!({"code": "A", "type": "standard", "is_automatic": true, "limit": 3, "application_method": {"type": "fixed", "target_type": "order", "value": 7}});
        assert!(new_promotion(auto_limit.as_object().unwrap()).is_none());
    }
}
