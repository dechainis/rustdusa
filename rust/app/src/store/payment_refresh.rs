//! `refreshPaymentCollectionForCartWorkflow` (`@medusajs/core-flows`), the last step of
//! `refreshCartItemsWorkflow`, which the line item, cart update and shipping method workflows
//! end with. See `rust/research/payment-refresh.md`.
//!
//! What Medusa does: it reads the cart's total and its payment collection; when the collection's
//! `raw_amount` equals the cart's `raw_total` (`MathBN.eq`) and the currencies are the same, it
//! does nothing. Otherwise, in parallel, it deletes **every** session of the collection
//! (`deletePaymentSessionsWorkflow`: the provider's `deletePayment`, then a hard delete of the
//! row, `payment.payment-session.deleted` each) and updates the collection's `amount` (the total's
//! raw value, written as `amount` = its number and `raw_amount` = `{ value, precision: 20 }`),
//! `currency_code` and `updated_at` (`payment.payment-collection.updated`). Both are module events
//! of the calling workflow's group. A cart without a collection is left as it is.
//!
//! Done here, inside the caller's transaction and after its own writes, so it reads the total
//! the caller leaves: [`refresh`]. It knows the case exactly when the cart has no live
//! collection, or one link to one live `not_paid` collection in the cart's currency, the cart has
//! no tax lines, adjustments or credit lines (the totals with those were not compared for a
//! collection's amount), and the collection has no session or one session of the system provider
//! that the provider deletes without a trace (`pending`, `requires_more`, `error` or `canceled`,
//! no payment). A new amount must be one a JavaScript number holds exactly. Anything else is
//! `None`: the caller drops its transaction and the request goes to Medusa.

use super::payment_collections::{DELETABLE, SYSTEM_PROVIDER, exact_amount, module_event};
use crate::{
    decimal::Dec,
    events::Event,
    totals::{self, Line},
};
use serde_json::json;
use sqlx::{Postgres, Row, Transaction};

/// What the refresh wrote: the collection whose amount changed, and the session it deleted.
#[derive(Debug, Default)]
pub struct Refreshed {
    collection: Option<String>,
    session: Option<String>,
}

impl Refreshed {
    /// The payment module's events of the refresh, in the caller's group `group` (before the
    /// workflow's own `cart.updated`): the deleted session, then the updated collection. Medusa
    /// runs both in parallel; the scenarios and the recorded cases compare events as a set.
    pub fn events(&self, group: &str) -> Vec<Event> {
        let mut events = Vec::new();
        if let Some(id) = &self.session {
            events.push(module_event(
                "payment.payment-session.deleted",
                id,
                ("payment", "payment_session", "deleted"),
                group,
            ));
        }
        if let Some(id) = &self.collection {
            events.push(module_event(
                "payment.payment-collection.updated",
                id,
                ("payment", "payment_collection", "updated"),
                group,
            ));
        }
        events
    }
}

/// `refreshPaymentCollectionForCartWorkflow` for `cart_id`, in the caller's transaction (the cart
/// row already locked): `Some` with what it wrote (nothing when the cart has no collection or the
/// amount is the same), `None` when the case is not the one described in the module doc.
pub async fn refresh(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
) -> Result<Option<Refreshed>, sqlx::Error> {
    let links = sqlx::query(
        "select p.id, p.currency_code, p.status = 'not_paid' as open, \
           p.raw_amount->>'value' as raw \
         from cart_payment_collection l \
         left join payment_collection p on p.id = l.payment_collection_id and p.deleted_at is null \
         where l.cart_id = $1 and l.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(&mut **tx)
    .await?;
    let collection = match links.as_slice() {
        [] => return Ok(Some(Refreshed::default())),
        [link] => link,
        _ => return Ok(None),
    };
    let (Some(id), Some(collection_currency), Some(true), Some(raw)) = (
        collection.get::<Option<String>, _>("id"),
        collection.get::<Option<String>, _>("currency_code"),
        collection.get::<Option<bool>, _>("open"),
        collection
            .get::<Option<String>, _>("raw")
            .and_then(|r| Dec::parse(&r)),
    ) else {
        return Ok(None);
    };
    let collection_id = id;
    sqlx::query("select 1 from payment_collection where id = $1 for update")
        .bind(&collection_id)
        .execute(&mut **tx)
        .await?;

    let Some((currency, total)) = cart_total(tx, cart_id).await? else {
        return Ok(None);
    };
    if collection_currency != currency {
        return Ok(None);
    }
    if total.sub(&raw).is_zero() {
        return Ok(Some(Refreshed::default()));
    }
    let Some(amount) = total.to_raw().and_then(|r| exact_amount(&r)) else {
        return Ok(None);
    };

    // `deletePaymentSessionsWorkflow`: every session of the collection.
    let sessions = sqlx::query(
        "select s.id, s.provider_id = $2 and s.status = any($3) \
           and not exists(select 1 from payment p where p.payment_session_id = s.id) as deletable \
         from payment_session s where s.payment_collection_id = $1 and s.deleted_at is null",
    )
    .bind(&collection_id)
    .bind(SYSTEM_PROVIDER)
    .bind(&DELETABLE[..])
    .fetch_all(&mut **tx)
    .await?;
    let session = match sessions.as_slice() {
        [] => None,
        [s] if s.get::<bool, _>("deletable") => Some(s.get::<String, _>("id")),
        _ => return Ok(None),
    };
    if let Some(session) = &session {
        sqlx::query("delete from payment_session where id = $1")
            .bind(session)
            .execute(&mut **tx)
            .await?;
    }

    // `updatePaymentCollectionStep`: the amount from the total's raw value; the currency is the
    // same, so the ORM leaves it out of the update.
    sqlx::query(
        "update payment_collection set amount = $2::numeric, raw_amount = $3, updated_at = $4 \
         where id = $1",
    )
    .bind(&collection_id)
    .bind(&amount)
    .bind(json!({ "value": amount, "precision": 20 }))
    .bind(super::cart_items::now())
    .execute(&mut **tx)
    .await?;
    Ok(Some(Refreshed {
        collection: Some(collection_id),
        session,
    }))
}

/// The cart's currency and `total` as the cart module computes it (`decorateCartTotals`, see
/// [`totals`]), read in the transaction, for a cart without tax lines, adjustments or credit
/// lines; `None` for anything else.
async fn cart_total(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
) -> Result<Option<(String, Dec)>, sqlx::Error> {
    let cart = sqlx::query(
        "select c.currency_code, \
           (select decimal_digits from currency where code = lower(c.currency_code) \
              and deleted_at is null) as digits, \
           exists(select 1 from cart_line_item i where i.cart_id = c.id and i.deleted_at is null \
                  and (exists(select 1 from cart_line_item_tax_line t \
                              where t.item_id = i.id and t.deleted_at is null) \
                       or exists(select 1 from cart_line_item_adjustment a \
                                 where a.item_id = i.id and a.deleted_at is null))) \
           or exists(select 1 from cart_shipping_method m \
                     where m.cart_id = c.id and m.deleted_at is null \
                     and (exists(select 1 from cart_shipping_method_tax_line t \
                                 where t.shipping_method_id = m.id and t.deleted_at is null) \
                          or exists(select 1 from cart_shipping_method_adjustment a \
                                    where a.shipping_method_id = m.id and a.deleted_at is null))) \
           or exists(select 1 from credit_line l where l.cart_id = c.id and l.deleted_at is null) \
             as more \
         from cart c where c.id = $1 and c.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(cart) = cart.filter(|c| !c.get::<bool, _>("more")) else {
        return Ok(None);
    };
    let items = sqlx::query(
        "select id, coalesce(raw_unit_price->>'value', unit_price::text) as price, \
         quantity::text as quantity, is_tax_inclusive \
         from cart_line_item where cart_id = $1 and deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(&mut **tx)
    .await?;
    let methods = sqlx::query(
        "select id, coalesce(raw_amount->>'value', amount::text) as price, is_tax_inclusive \
         from cart_shipping_method where cart_id = $1 and deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(&mut **tx)
    .await?;
    let line = |r: &sqlx::postgres::PgRow, with_quantity: bool| -> Option<Line> {
        Some(Line {
            key: r.get("id"),
            price: Dec::parse(&r.get::<String, _>("price"))?,
            quantity: match with_quantity {
                true => Some(Dec::parse(&r.get::<String, _>("quantity"))?),
                false => None,
            },
            tax_inclusive: r.get("is_tax_inclusive"),
            rates: Vec::new(),
            adjustments: Vec::new(),
        })
    };
    let (Some(items), Some(shipping_methods)) = (
        items.iter().map(|r| line(r, true)).collect(),
        methods.iter().map(|r| line(r, false)).collect(),
    ) else {
        return Ok(None);
    };
    let input = totals::Cart {
        items,
        shipping_methods,
        credit_lines: Vec::new(),
        currency_digits: cart
            .get::<Option<i32>, _>("digits")
            .and_then(|d| u32::try_from(d).ok()),
    };
    let total = totals::cart_totals(&input)
        .and_then(|t| t.cart.into_iter().find(|(n, _)| *n == "total"))
        .map(|(_, total)| total);
    Ok(total.map(|t| (cart.get("currency_code"), t)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_of_a_refresh() {
        assert!(Refreshed::default().events("g").is_empty());
        let refreshed = Refreshed {
            collection: Some("pay_col_1".into()),
            session: Some("payses_1".into()),
        };
        let events = refreshed.events("g");
        let names: Vec<_> = events.iter().map(|e| e.name).collect();
        assert_eq!(
            names,
            [
                "payment.payment-session.deleted",
                "payment.payment-collection.updated"
            ]
        );
        assert_eq!(events[1].data, json!({ "id": "pay_col_1" }));
        assert_eq!(events[1].metadata["object"], "payment_collection");
        assert_eq!(events[1].metadata["action"], "updated");
        assert!(events.iter().all(|e| e.internal));
    }
}
