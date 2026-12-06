//! `POST` and `DELETE /store/carts/:id/promotions`, as Medusa 2.23 answers them:
//! `updateCartPromotionsWorkflow` (`@medusajs/core-flows`) with the promotion module's
//! `computeActions` (`@medusajs/promotion`). See `rust/research/promotions.md` for the whole
//! workflow and what is left to Medusa.
//!
//! What the workflow does, and this port with it:
//! - the codes to apply (`getPromotionCodesToApply`): the codes of the cart's adjustments, minus
//!   the body's on `DELETE`, none on a `POST` with an empty list (`REPLACE`), plus the body's on
//!   a `POST`, each of which must be a promotion's code (else Medusa's 400);
//! - `computeActions`: every adjustment with a code is removed, and each promotion to apply adds
//!   one adjustment per line item it discounts ([`item_amounts`]);
//! - the adjustments are soft-deleted and inserted (the amount reaches the cart module as a
//!   JavaScript number), and the `cart_promotion` links replaced by the codes of the new
//!   adjustments (`updateCartPromotionsStep` with `REPLACE`: every live link is soft-deleted,
//!   then one is upserted per promotion applied: a link to the same promotion, dismissed now or
//!   before, is revived with a new id and its old dates);
//! - shipping methods and the payment collection are refreshed, which writes nothing on a cart
//!   with neither;
//! - the module events: `cart.line-item-adjustment.deleted` / `.created` per adjustment,
//!   `LinkCartPromotion.detached` / `.attached` with the link ids; no `cart.updated`;
//! - the answer is the cart as a read gives it.
//!
//! Answered here, for an anonymous JSON request whose body is exactly `{ "promo_codes": [...] }`,
//! on an open cart without shipping methods, payment collection or item tax lines, whose
//! adjustments all have a code, in a store without automatic promotions, when the codes to apply
//! end up being:
//! - none: the adjustments and live links are soft-deleted;
//! - one: every coded adjustment is removed and the promotion computed alone, when it is a
//!   standard, active promotion without campaign, rules, usage limit or tax-inclusive amounts,
//!   whose application method targets the items (or the order) with a percentage or a fixed
//!   amount, allocated `across` or `each`, in the cart's currency (or none).
//!
//! Left to Medusa: unknown codes, several promotions at once (their order and what each leaves
//! to the next), drafts, campaigns, rules, buy-get, shipping promotions, carts with shipping
//! methods, payment collections or taxes, and every error.

use super::{answerable, cart_items, carts, is_id, new_id};
use crate::{Shared, decimal::Dec, events::Event, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};
use std::collections::BTreeSet;

/// `POST` and `DELETE /store/carts/:id/promotions`; any other method goes to Medusa.
pub async fn promotions(
    State(state): State<Shared>,
    Path(cart_id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method != Method::POST && method != Method::DELETE {
        return state.upstream.forward(req).await;
    }
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({ "type": "invalid_data", "message": "request body could not be read" }),
        );
    };
    let action = match (method == Method::DELETE, promo_codes(&bytes)) {
        (true, Some(codes)) => Some(Action::Remove(codes)),
        (false, Some(codes)) if codes.is_empty() => Some(Action::Replace),
        (false, Some(codes)) => Some(Action::Add(codes)),
        (_, None) => None,
    };
    let answer = match action {
        Some(action) => {
            let work = update(&state, &cart_id, &parts.headers, parts.uri.query(), action);
            crate::locking::hold(&state.locking, &cart_id, crate::locking::CART, work).await
        }
        None => Ok(None),
    };
    let req = Request::from_parts(parts, Body::from(bytes));
    let what = if method == Method::POST {
        "add promotions"
    } else {
        "remove promotions"
    };
    super::cart_depth::or_refuse(
        &state,
        super::cart_depth::Route::Promotions,
        req,
        what,
        answer,
    )
    .await
}

/// `PromotionActions`, as the route picks it: `ADD` for a `POST` with codes, `REPLACE` for a
/// `POST` with none, `REMOVE` for a `DELETE`.
enum Action {
    Add(Vec<String>),
    Replace,
    Remove(Vec<String>),
}

/// The codes of a body that is exactly `{ "promo_codes": [<string>, ...] }` (Medusa's strict
/// schema), each a plain code: anything else goes to Medusa, which owns the validation errors.
fn promo_codes(body: &[u8]) -> Option<Vec<String>> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let body = value.as_object()?;
    let codes = body.get("promo_codes")?.as_array()?;
    if body.len() != 1 || codes.len() > 20 {
        return None;
    }
    codes
        .iter()
        .map(|c| {
            let c = c.as_str()?;
            (!c.is_empty() && c.len() <= 64 && c.bytes().all(|b| b.is_ascii_graphic()))
                .then(|| c.to_owned())
        })
        .collect()
}

/// A line item as `computeActions` sees it in the cart's context.
struct Item {
    id: String,
    quantity: Dec,
    /// `subtotal` from the cart's totals: the unit price times the quantity (no tax lines).
    subtotal: Dec,
    is_discountable: bool,
}

/// The application method of the one promotion applied here.
struct Method_ {
    percentage: bool,
    across: bool,
    value: Dec,
    max_quantity: Option<Dec>,
}

async fn update(
    state: &Shared,
    cart_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
    action: Action,
) -> Result<Option<Response>, sqlx::Error> {
    let (Some(_), Some(node), true) = (
        state.events.as_ref(),
        cart_items::plain_request(headers, query, true),
        is_id(cart_id),
    ) else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }

    let mut tx = state.db.begin().await?;
    // The cart, locked for this transaction. A completed cart (Medusa's 400), shipping methods
    // (the refresh of their prices), a payment collection (its refresh) and an automatic
    // promotion (always computed) send the request to Medusa.
    let cart = sqlx::query(
        "select c.currency_code, \
           c.completed_at is not null \
           or exists(select 1 from cart_shipping_method m where m.cart_id = c.id and m.deleted_at is null) \
           or exists(select 1 from cart_payment_collection l where l.cart_id = c.id and l.deleted_at is null) \
           or exists(select 1 from promotion p where p.is_automatic and p.deleted_at is null) \
           or exists(select 1 from cart_line_item i join cart_line_item_tax_line t \
                       on t.item_id = i.id and t.deleted_at is null \
                     where i.cart_id = c.id and i.deleted_at is null) as more \
         from cart c where c.id = $1 and c.deleted_at is null for update of c",
    )
    .bind(cart_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(cart) = cart else {
        return Ok(None);
    };
    if cart.get::<bool, _>("more") {
        return Ok(None);
    }
    let currency: String = cart.get("currency_code");

    // The adjustments `computeActions` removes: every live one with a code. One without a code
    // stays, which was not compared.
    let adjustments = sqlx::query(
        "select a.id, a.code from cart_line_item_adjustment a \
         join cart_line_item i on i.id = a.item_id and i.deleted_at is null \
         where i.cart_id = $1 and a.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut adjustment_ids = Vec::with_capacity(adjustments.len());
    let mut applied = BTreeSet::new();
    for a in &adjustments {
        let Some(code) = a.get::<Option<String>, _>("code").filter(|c| !c.is_empty()) else {
            return Ok(None);
        };
        adjustment_ids.push(a.get::<String, _>("id"));
        applied.insert(code);
    }

    // `getPromotionCodesToApply`.
    let mut to_apply = applied.clone();
    match &action {
        Action::Remove(codes) => {
            for code in codes {
                to_apply.remove(code);
            }
        }
        Action::Replace => to_apply.clear(),
        Action::Add(codes) => {
            // Each code must name a promotion (a draft or deleted one too, as Medusa's query
            // reads them); an unknown one is Medusa's 400.
            let known: Vec<String> = sqlx::query_scalar(
                "select code from promotion where code = any($1) and deleted_at is null",
            )
            .bind(codes)
            .fetch_all(&mut *tx)
            .await?;
            if codes.iter().any(|c| !known.contains(c)) {
                return Ok(None);
            }
            to_apply.extend(codes.iter().cloned());
        }
    }

    let at = cart_items::now();
    let mut created: Vec<String> = Vec::new();
    let mut link_created: Option<String> = None;
    let mut promotion_id: Option<String> = None;
    match to_apply.len() {
        0 => {}
        // One promotion: every coded adjustment is removed first, so it is computed alone, with
        // nothing applied before it.
        1 => {
            let code = to_apply.iter().next().expect("one code");
            let Some((id, method)) = simple_promotion(&mut tx, code, &currency).await? else {
                return Ok(None);
            };
            let Some(items) = items(&mut tx, cart_id).await? else {
                return Ok(None);
            };
            let Some(amounts) = item_amounts(&items, &method) else {
                return Ok(None);
            };
            for (item_id, amount) in amounts {
                // The computed actions reach the step that creates the adjustments as JSON: the
                // amount is a JavaScript number by then, and both columns hold its decimal.
                let Some(raw) = js_amount(&amount) else {
                    return Ok(None);
                };
                let adjustment_id = new_id("caliadj");
                sqlx::query(
                    "insert into cart_line_item_adjustment (id, promotion_id, code, amount, \
                       raw_amount, created_at, updated_at, item_id, is_tax_inclusive) \
                     values ($1, $2, $3, $4::numeric, $5, $6, $6, $7, false)",
                )
                .bind(&adjustment_id)
                .bind(&id)
                .bind(code)
                .bind(&raw)
                .bind(json!({ "value": raw, "precision": 20 }))
                .bind(at)
                .bind(&item_id)
                .execute(&mut *tx)
                .await?;
                created.push(adjustment_id);
            }
            promotion_id = Some(id);
        }
        _ => return Ok(None),
    }

    // `removeLineItemAdjustmentsStep`: the cart module's soft delete.
    if !adjustment_ids.is_empty() {
        sqlx::query(
            "update cart_line_item_adjustment set deleted_at = $2, updated_at = $2 \
             where id = any($1)",
        )
        .bind(&adjustment_ids)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    }
    // `updateCartPromotionsStep` with `REPLACE`: every live link dismissed (soft-deleted), then
    // one for the promotion the new adjustments carry.
    let dismissed: Vec<String> = sqlx::query_scalar(
        "update cart_promotion set deleted_at = $2, updated_at = $2 \
         where cart_id = $1 and deleted_at is null returning id",
    )
    .bind(cart_id)
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    if let (Some(promotion), false) = (&promotion_id, created.is_empty()) {
        let link_id = new_id("cartpromo");
        // The link module's `upsertMany` on the primary key: a new row with the table's default
        // dates, or the earlier row (dismissed just above, or before) revived with the new id,
        // its dates kept.
        sqlx::query(
            "insert into cart_promotion (id, cart_id, promotion_id) values ($1, $2, $3) \
             on conflict (cart_id, promotion_id) do update set id = excluded.id, deleted_at = null",
        )
        .bind(&link_id)
        .bind(cart_id)
        .bind(promotion)
        .execute(&mut *tx)
        .await?;
        link_created = Some(link_id);
    }
    tx.commit().await?;

    // The module events, in one group as Medusa releases them: an adjustment's `created` or
    // `deleted` each, and the link module's `detached` / `attached` with the link ids (one id
    // alone, several as a list).
    let group = ulid::Ulid::new().to_string();
    let adjustment = |id: &String, action: &'static str| {
        let name = if action == "created" {
            "cart.line-item-adjustment.created"
        } else {
            "cart.line-item-adjustment.deleted"
        };
        module_event(
            name,
            json!({ "id": id }),
            ("cart", "line_item_adjustment", action),
            &group,
        )
    };
    let link = |ids: &[String], action: &'static str| {
        let name = if action == "attached" {
            "LinkCartPromotion.attached"
        } else {
            "LinkCartPromotion.detached"
        };
        let id = match ids {
            [one] => json!(one),
            many => json!(many),
        };
        module_event(
            name,
            json!({ "id": id }),
            (
                "CartCartPromotionPromotionLink",
                "LinkCartPromotion",
                action,
            ),
            &group,
        )
    };
    let mut events: Vec<Event> = adjustment_ids
        .iter()
        .map(|id| adjustment(id, "deleted"))
        .chain(created.iter().map(|id| adjustment(id, "created")))
        .collect();
    if !dismissed.is_empty() {
        events.push(link(&dismissed, "detached"));
    }
    if let Some(id) = link_created {
        events.push(link(&[id], "attached"));
    }
    if let (Some(bus), false) = (state.events.as_ref(), events.is_empty())
        && let Err(err) = bus.emit(events).await
    {
        eprintln!(
            "rustdusa: promotions of cart {cart_id} updated, but its events were not published: {err}"
        );
    }

    carts::answer_cart(state, cart_id, &node, headers, query)
        .await
        .map(Some)
}

/// The promotion of `code`, when it is one this port applies (see the module's doc): its id and
/// application method.
async fn simple_promotion(
    tx: &mut Transaction<'_, Postgres>,
    code: &str,
    currency: &str,
) -> Result<Option<(String, Method_)>, sqlx::Error> {
    let row = sqlx::query(
        "select p.id, p.type::text = 'standard' and p.status::text = 'active' \
           and p.campaign_id is null and not p.is_automatic and not p.is_tax_inclusive \
           and p.\"limit\" is null \
           and m.apply_to_quantity is null and m.buy_rules_min_quantity is null \
           and not exists(select 1 from promotion_promotion_rule r \
                          join promotion_rule pr on pr.id = r.promotion_rule_id and pr.deleted_at is null \
                          where r.promotion_id = p.id) \
           and not exists(select 1 from application_method_target_rules r \
                          join promotion_rule pr on pr.id = r.promotion_rule_id and pr.deleted_at is null \
                          where r.application_method_id = m.id) \
           and not exists(select 1 from application_method_buy_rules r \
                          join promotion_rule pr on pr.id = r.promotion_rule_id and pr.deleted_at is null \
                          where r.application_method_id = m.id) as plain, \
           m.type::text as type, m.target_type::text as target_type, m.allocation::text as allocation, \
           m.max_quantity, m.currency_code, coalesce(m.raw_value->>'value', m.value::text) as value \
         from promotion p \
         join promotion_application_method m on m.promotion_id = p.id and m.deleted_at is null \
         where p.code = $1 and p.deleted_at is null",
    )
    .bind(code)
    .fetch_all(&mut **tx)
    .await?;
    let [row] = row.as_slice() else {
        return Ok(None);
    };
    let percentage = match row.get::<String, _>("type").as_str() {
        "percentage" => true,
        "fixed" => false,
        _ => return Ok(None),
    };
    let target = row.get::<String, _>("target_type");
    let across = match (
        target.as_str(),
        row.get::<Option<String>, _>("allocation").as_deref(),
    ) {
        ("items" | "order", Some("across")) => true,
        ("items" | "order", Some("each")) => false,
        _ => return Ok(None),
    };
    let currency_ok = row
        .get::<Option<String>, _>("currency_code")
        .is_none_or(|c| c == currency);
    let value = row
        .get::<Option<String>, _>("value")
        .and_then(|v| Dec::parse(&v));
    let max_quantity = row.get::<Option<i32>, _>("max_quantity");
    let (true, true, Some(value)) = (row.get::<bool, _>("plain"), currency_ok, value) else {
        return Ok(None);
    };
    // `across` takes no maximum quantity (Medusa refuses one when the promotion is created).
    if across && max_quantity.is_some() || value.le(&Dec::zero()) {
        return Ok(None);
    }
    Ok(Some((
        row.get("id"),
        Method_ {
            percentage,
            across,
            value,
            max_quantity: max_quantity.map(|q| Dec::from(i64::from(q))),
        },
    )))
}

/// The cart's live items as `computeActions` reads them, in the order Postgres gives them (Medusa
/// reads them with no ORDER BY; each item's amount does not depend on the others'). `None` when a
/// price is not a plain decimal or a subtotal would not come back the same through the
/// JavaScript number the workflow passes it as.
async fn items(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
) -> Result<Option<Vec<Item>>, sqlx::Error> {
    let rows = sqlx::query(
        "select id, coalesce(raw_unit_price->>'value', unit_price::text) as price, \
           quantity::text as quantity, is_discountable \
         from cart_line_item where cart_id = $1 and deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(&mut **tx)
    .await?;
    let mut items = Vec::with_capacity(rows.len());
    for r in &rows {
        let (Some(price), Some(quantity)) = (
            Dec::parse(&r.get::<String, _>("price")),
            Dec::parse(&r.get::<String, _>("quantity")),
        ) else {
            return Ok(None);
        };
        let subtotal = price.mul(&quantity);
        if !survives_number(&subtotal) {
            return Ok(None);
        }
        items.push(Item {
            id: r.get("id"),
            quantity,
            subtotal,
            is_discountable: r.get("is_discountable"),
        });
    }
    Ok(Some(items))
}

/// The decimal a JavaScript number prints for `d` (`String(d.toNumber())`), as Medusa stores
/// it back (`toPrecision(20)`, trailing zeros trimmed). `None` outside the range where a
/// JavaScript number prints without an exponent (from 1e-6 to 1e21), or where the shortest
/// digits are more than the 20 a raw value keeps.
fn js_amount(d: &Dec) -> Option<String> {
    let n = d.to_f64();
    if !n.is_finite() || n != 0.0 && !(1e-6..1e21).contains(&n.abs()) {
        return None;
    }
    let printed = n.to_string();
    let parsed = Dec::parse(&printed)?;
    let raw = parsed.to_raw()?;
    Dec::parse(&raw)
        .is_some_and(|r| r.sub(&parsed).is_zero())
        .then_some(raw)
}

/// Whether the decimal comes back the same after a trip through a JavaScript number.
fn survives_number(d: &Dec) -> bool {
    js_amount(d)
        .and_then(|a| Dec::parse(&a))
        .is_some_and(|a| a.sub(d).is_zero())
}

fn lt(a: &Dec, b: &Dec) -> bool {
    !b.le(a)
}

fn min(a: Dec, b: Dec) -> Dec {
    if b.le(&a) { b } else { a }
}

/// `MEDUSA_EPSILON`.
fn epsilon() -> Dec {
    Dec::parse("0.0001").expect("a decimal")
}

/// `applyPromotionToItems` for one standard promotion and nothing applied before
/// (`appliedPromotionsMap` empty): each discounted item's id and its adjustment's amount, in the
/// items' order. `None` where bignumber.js would divide by zero.
fn item_amounts(items: &[Item], method: &Method_) -> Option<Vec<(String, Dec)>> {
    // `getValidItemsForPromotion` without target rules.
    let applicable: Vec<&Item> = items
        .iter()
        .filter(|i| i.is_discountable && lt(&Dec::zero(), &i.subtotal))
        .collect();
    if applicable.is_empty() {
        return Some(Vec::new());
    }
    let zero = Dec::zero();
    let hundred = Dec::from(100);
    let one = Dec::from(1);
    let eps = epsilon();
    let mut lines_amount = Dec::zero();
    if method.across {
        for i in &applicable {
            lines_amount = lines_amount.add(&i.subtotal).sub(&zero);
        }
        if lines_amount.le(&zero) {
            return Some(Vec::new());
        }
    }
    let mut out = Vec::new();
    for item in applicable {
        // `calculateAdjustmentAmountFromPromotion`.
        let amount = if method.across {
            let quantity = match &method.max_quantity {
                Some(max) => min(item.quantity.clone(), max.clone()),
                None => item.quantity.clone(),
            };
            let line_amount = item.subtotal.div(&item.quantity)?.mul(&quantity);
            let applicable = line_amount.sub(&zero);
            if applicable.le(&eps) {
                zero.clone()
            } else {
                let value = if method.percentage {
                    method.value.div(&hundred)?.mul(&applicable)
                } else {
                    // `getPromotionValueForFixed` with `across`.
                    let for_item = applicable.div(&lines_amount)?.mul(&method.value);
                    if for_item.le(&applicable) {
                        for_item
                    } else {
                        let percentage = applicable.mul(&hundred).div(&for_item)?;
                        for_item.mul(&percentage.div(&hundred)?)
                    }
                };
                let value = min(value, applicable);
                if value.le(&eps) { zero.clone() } else { value }
            }
        } else {
            let remaining = item.subtotal.sub(&zero);
            let unit = item.subtotal.div(&item.quantity)?;
            let max_quantity = method.max_quantity.clone().unwrap_or_else(|| one.clone());
            let applicable = min(remaining, unit.mul(&max_quantity));
            if applicable.le(&eps) {
                zero.clone()
            } else {
                let value = if method.percentage {
                    method.value.div(&hundred)?.mul(&applicable)
                } else {
                    // `getPromotionValueForFixed` with `each`.
                    let quantity = min(item.quantity.clone(), max_quantity);
                    min(method.value.mul(&quantity), applicable.clone())
                };
                let value = min(value, applicable);
                if value.le(&eps) { zero.clone() } else { value }
            }
        };
        if amount.le(&zero) {
            continue;
        }
        out.push((item.id.clone(), amount));
    }
    Some(out)
}

fn module_event(
    name: &'static str,
    data: Value,
    (source, object, action): (&str, &str, &str),
    group: &str,
) -> Event {
    let metadata: Map<String, Value> = [
        ("source", source),
        ("object", object),
        ("action", action),
        ("eventGroupId", group),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.into()))
    .collect();
    Event {
        name,
        data,
        metadata,
        internal: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, price: &str, quantity: i64) -> Item {
        let quantity = Dec::from(quantity);
        Item {
            id: id.to_owned(),
            subtotal: Dec::parse(price).unwrap().mul(&quantity),
            quantity,
            is_discountable: true,
        }
    }

    fn amounts(items: &[Item], method: &Method_) -> Vec<(String, String)> {
        item_amounts(items, method)
            .unwrap()
            .into_iter()
            .map(|(id, a)| (id, js_amount(&a).unwrap()))
            .collect()
    }

    /// What Medusa wrote for the fixture's promotions on a recorded cart
    /// (`zz-store-promotions-011`, `-009`, `-003`).
    #[test]
    fn amounts_are_medusas() {
        let items = [
            item("a", "10", 4),
            item("b", "2.75", 1),
            item("c", "10", 1),
            item("d", "2.75", 1_000_008),
        ];
        let fixed_across = Method_ {
            percentage: false,
            across: true,
            value: Dec::from(15),
            max_quantity: None,
        };
        assert_eq!(
            amounts(&items, &fixed_across),
            [
                ("a".to_owned(), "0.00021817588776450525".to_owned()),
                ("d".to_owned(), "14.99971228054801".to_owned()),
            ]
        );
        let fixed_each = Method_ {
            percentage: false,
            across: false,
            value: Dec::from(5),
            max_quantity: Some(Dec::from(2)),
        };
        let got = amounts(&items, &fixed_each);
        assert_eq!(got[0].1, "10");
        assert_eq!(got[1].1, "2.75");
        assert_eq!(got[3].1, "5.5");
        let percent = Method_ {
            percentage: true,
            across: true,
            value: Dec::from(10),
            max_quantity: None,
        };
        let got = amounts(&items, &percent);
        assert_eq!(got[0].1, "4");
        assert_eq!(got[1].1, "0.275");
        assert_eq!(got[3].1, "275002.2");
    }

    #[test]
    fn codes_body() {
        assert_eq!(
            promo_codes(br#"{"promo_codes":["A"]}"#),
            Some(vec!["A".to_owned()])
        );
        assert_eq!(promo_codes(br#"{"promo_codes":[]}"#), Some(vec![]));
        assert!(promo_codes(br#"{"promo_codes":"A"}"#).is_none());
        assert!(promo_codes(br#"{"promo_codes":["A"],"x":1}"#).is_none());
        assert!(promo_codes(br#"{"promo_codes":[""]}"#).is_none());
    }
}
