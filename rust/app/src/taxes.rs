//! The tax lines of a cart, as Medusa 2.23 computes and writes them: `getItemTaxLinesStep`
//! (`@medusajs/core-flows`), `getTaxLines` of the tax module (`@medusajs/tax`) with its system
//! provider, and the cart module's `setLineItemTaxLines` / `setShippingMethodTaxLines`
//! (`updateTaxLinesWorkflow`) or `upsertLineItemTaxLines` / `upsertShippingMethodTaxLines`
//! (`upsertTaxLinesWorkflow`). Shared by `POST /store/carts/:id` (a forced refresh),
//! `POST /store/carts/:id/taxes` and `POST /store/carts/:id/shipping-methods`. See
//! `rust/research/taxes.md` for the whole model.
//!
//! What is ported:
//! - the context (`normalizeTaxModuleContext`): no line unless the region computes taxes by
//!   itself or the calculation is forced; forced without a country is Medusa's 400 (left to it);
//!   the country and the address's province, lower case;
//! - the rates (`getTaxLines`): the tax regions of the country without a province and of the
//!   country and that province (live ones); none without the first; each item's candidates (the
//!   defaults, and the rates with a rule on the item's product or product type, or on the
//!   method's shipping option), scored as `prioritizeRates` does; the best one, and when it is
//!   combinable and its region has a parent, the parent region's best one;
//! - the lines of the system provider (`tp_system`): one per rate, `provider_id` `system`, the
//!   rate's name, code and rate (`rate || 0`);
//! - the writes: new rows with new ids, and (for a set) every other live tax line of the cart's
//!   items or shipping methods soft-deleted; the cart module's events for each.
//!
//! Declined (left to Medusa): another tax provider, two candidates with the best score (Medusa
//! takes the first in the order Postgres returns them, with no ORDER BY), soft-deleted rules, a
//! province or country that is not plain ASCII (JavaScript and Postgres lower case differ),
//! and gift card items.

use crate::{events::Event, store::new_id};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

/// The tax provider of a plain Medusa's tax regions, and the identifier its lines carry.
const SYSTEM_PROVIDER: &str = "tp_system";

/// What the tax module is asked with: the address's country and province, lower case.
#[derive(Debug, Clone, PartialEq)]
pub struct Context {
    country: String,
    province: Option<String>,
}

/// `normalizeTaxModuleContext`: `Some(None)` when no tax line is asked for (the region does not
/// compute taxes by itself and nothing forces it, or the address has no country), `Some(context)`
/// otherwise, and `None` (declined) for Medusa's 400 (forced without a country) or a code that
/// is not plain ASCII.
pub fn context(
    automatic: bool,
    forced: bool,
    country: Option<&str>,
    province: Option<&str>,
) -> Option<Option<Context>> {
    if !automatic && !forced {
        return Some(None);
    }
    let country = country.filter(|c| !c.is_empty());
    let Some(country) = country else {
        return (!forced).then_some(None);
    };
    // `normalizeRegionCodes`: `toLowerCase()`, the same as Postgres only for ASCII.
    let plain = |s: &str| s.is_ascii();
    if !plain(country) || province.is_some_and(|p| !plain(p)) {
        return None;
    }
    Some(Some(Context {
        country: country.to_ascii_lowercase(),
        // An empty province is no province (`province_code ? ... : null`).
        province: province
            .filter(|p| !p.is_empty())
            .map(str::to_ascii_lowercase),
    }))
}

/// An item or a shipping method, as the tax module gets it.
#[derive(Debug, Clone)]
pub enum Target {
    Item {
        id: String,
        product_id: Option<String>,
        product_type_id: Option<String>,
    },
    Method {
        id: String,
        shipping_option_id: Option<String>,
    },
}

impl Target {
    fn id(&self) -> &str {
        match self {
            Target::Item { id, .. } | Target::Method { id, .. } => id,
        }
    }
}

/// A tax line to write: its item's or method's id and the rate it copies.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub owner: String,
    pub rate_id: String,
}

/// A candidate rate, with what `prioritizeRates` looks at.
#[derive(Debug, Clone)]
struct Rate {
    id: String,
    region_id: String,
    is_default: bool,
    is_combinable: bool,
    /// The rate's region is a province (`province_code` not null).
    province: bool,
    /// The rate's region's parent.
    parent_id: Option<String>,
    /// The rate's live rules, as (reference, reference id).
    rules: Vec<(String, String)>,
}

/// `checkRuleMatches` and `prioritizeRates`: the score of a candidate for a target (1 is best).
fn score(rate: &Rate, target: &Target) -> u8 {
    let matching: Vec<&str> = rate
        .rules
        .iter()
        .filter(|(reference, id)| match target {
            Target::Method {
                shipping_option_id, ..
            } => reference == "shipping_option" && Some(id) == shipping_option_id.as_ref(),
            Target::Item {
                product_id,
                product_type_id,
                ..
            } => {
                (reference == "product" && Some(id) == product_id.as_ref())
                    || (reference == "product_type" && Some(id) == product_type_id.as_ref())
            }
        })
        .map(|(reference, _)| reference.as_str())
        .collect();
    let shipping = matches!(target, Target::Method { .. });
    let product = matching.contains(&"product");
    // Quirk kept: true for any matching rule, a product rule included.
    let product_type = !matching.is_empty();
    let shipping_match = shipping && !matching.is_empty();
    match (
        rate.province,
        shipping_match || product,
        product_type,
        rate.is_default,
    ) {
        (true, true, _, _) => 1,
        (true, false, true, _) => 2,
        (true, false, false, true) => 3,
        (false, true, _, _) => 4,
        (false, false, true, _) => 5,
        (false, false, false, true) => 6,
        _ => 7,
    }
}

/// `rateMatchesQuery`: a default rate, or one with a rule on the target.
fn applies(rate: &Rate, target: &Target) -> bool {
    rate.is_default
        || rate.rules.iter().any(|(reference, id)| match target {
            Target::Method {
                shipping_option_id, ..
            } => reference == "shipping_option" && Some(id) == shipping_option_id.as_ref(),
            Target::Item {
                product_id,
                product_type_id,
                ..
            } => {
                (reference == "product" && Some(id) == product_id.as_ref())
                    || (reference == "product_type" && Some(id) == product_type_id.as_ref())
            }
        })
}

/// `getTaxRatesForItem`: the rates of one target, in order. `None` when the order Postgres
/// returns the candidates in would decide (two with the best score).
fn rates_for<'a>(target: &Target, candidates: &'a [Rate]) -> Option<Vec<&'a Rate>> {
    let mut scored: Vec<(u8, &Rate)> = candidates
        .iter()
        .filter(|r| applies(r, target))
        .map(|r| (score(r, target), r))
        .collect();
    scored.sort_by_key(|(s, _)| *s);
    let Some(&(best_score, best)) = scored.first() else {
        return Some(Vec::new());
    };
    if scored.iter().filter(|(s, _)| *s == best_score).count() > 1 {
        return None;
    }
    let mut rates = vec![best];
    if let (true, Some(parent)) = (best.is_combinable, &best.parent_id) {
        let of_parent: Vec<&(u8, &Rate)> = scored
            .iter()
            .filter(|(_, r)| &r.region_id == parent)
            .collect();
        if let Some(&&(parent_score, parent_rate)) = of_parent.first() {
            if of_parent.iter().filter(|(s, _)| *s == parent_score).count() > 1 {
                return None;
            }
            rates.push(parent_rate);
        }
    }
    Some(rates)
}

/// `getTaxLines` with the system provider: the lines of `targets` (all items or all shipping
/// methods, as the step asks for them), in the provider's order (each target's rates in turn).
/// `None` when declined (see the module's doc).
pub async fn lines(
    tx: &mut Transaction<'_, Postgres>,
    ctx: &Context,
    targets: &[Target],
) -> Result<Option<Vec<Line>>, sqlx::Error> {
    if targets.is_empty() {
        return Ok(Some(Vec::new()));
    }
    // The tax regions of the country (no province) and of the country and province.
    let regions = sqlx::query(
        "select id, province_code, provider_id from tax_region \
         where deleted_at is null and country_code = $1 \
           and (province_code is null or province_code = $2)",
    )
    .bind(&ctx.country)
    .bind(&ctx.province)
    .fetch_all(&mut **tx)
    .await?;
    let Some(parent) = regions
        .iter()
        .find(|r| r.get::<Option<String>, _>("province_code").is_none())
    else {
        return Ok(Some(Vec::new()));
    };
    if parent.get::<Option<String>, _>("provider_id").as_deref() != Some(SYSTEM_PROVIDER) {
        return Ok(None);
    }
    let region_ids: Vec<String> = regions.iter().map(|r| r.get("id")).collect();

    // Every live rate of those regions, with its live rules; a deleted rule was not checked.
    let rows = sqlx::query(
        "select t.id, t.tax_region_id, t.is_default, t.is_combinable, \
           g.province_code is not null as province, g.parent_id, \
           coalesce((select array_agg(r.reference || ':' || r.reference_id) from tax_rate_rule r \
             where r.tax_rate_id = t.id and r.deleted_at is null), '{}') as rules, \
           exists(select 1 from tax_rate_rule r where r.tax_rate_id = t.id \
             and r.deleted_at is not null) as deleted_rules \
         from tax_rate t join tax_region g on g.id = t.tax_region_id \
         where t.deleted_at is null and t.tax_region_id = any($1)",
    )
    .bind(&region_ids)
    .fetch_all(&mut **tx)
    .await?;
    let mut candidates = Vec::new();
    for r in &rows {
        if r.get::<bool, _>("deleted_rules") {
            return Ok(None);
        }
        let mut rules = Vec::new();
        for rule in r.get::<Vec<String>, _>("rules") {
            let Some((reference, id)) = rule.split_once(':') else {
                return Ok(None);
            };
            rules.push((reference.to_owned(), id.to_owned()));
        }
        candidates.push(Rate {
            id: r.get("id"),
            region_id: r.get("tax_region_id"),
            is_default: r.get("is_default"),
            is_combinable: r.get("is_combinable"),
            province: r.get("province"),
            parent_id: r.get("parent_id"),
            rules,
        });
    }

    let mut lines = Vec::new();
    for target in targets {
        let Some(rates) = rates_for(target, &candidates) else {
            return Ok(None);
        };
        lines.extend(rates.into_iter().map(|rate| Line {
            owner: target.id().to_owned(),
            rate_id: rate.id.clone(),
        }));
    }
    Ok(Some(lines))
}

/// The cart's live items, as `getItemTaxLinesStep` sends them. `None` when one is a gift card
/// (left out of the lines, a case not checked here).
pub async fn cart_items(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
) -> Result<Option<Vec<Target>>, sqlx::Error> {
    let rows = sqlx::query(
        "select id, product_id, product_type_id, is_giftcard from cart_line_item \
         where cart_id = $1 and deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(&mut **tx)
    .await?;
    if rows.iter().any(|r| r.get::<bool, _>("is_giftcard")) {
        return Ok(None);
    }
    Ok(Some(
        rows.iter()
            .map(|r| Target::Item {
                id: r.get("id"),
                product_id: r.get("product_id"),
                product_type_id: r.get("product_type_id"),
            })
            .collect(),
    ))
}

/// The cart's live shipping methods, as `getItemTaxLinesStep` sends them.
pub async fn cart_methods(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
) -> Result<Vec<Target>, sqlx::Error> {
    let rows = sqlx::query(
        "select id, shipping_option_id from cart_shipping_method \
         where cart_id = $1 and deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| Target::Method {
            id: r.get("id"),
            shipping_option_id: r.get("shipping_option_id"),
        })
        .collect())
}

/// The tax lines a write created and soft-deleted, for the cart module's events.
#[derive(Debug, Default)]
pub struct Written {
    pub items_created: Vec<String>,
    pub items_deleted: Vec<String>,
    pub methods_created: Vec<String>,
    pub methods_deleted: Vec<String>,
}

impl Written {
    /// The cart module's events, `cart.line-item-tax-line.<action>` and
    /// `cart.shipping-method-tax-line.<action>`, in the event group `group`.
    pub fn events(&self, group: &str) -> Vec<Event> {
        let module = |object: &str, action: &str| -> Map<String, Value> {
            [
                ("source", "cart"),
                ("object", object),
                ("action", action),
                ("eventGroupId", group),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.into()))
            .collect()
        };
        let mut events = Vec::new();
        for (ids, name, object, action) in [
            (
                &self.items_created,
                "cart.line-item-tax-line.created",
                "line_item_tax_line",
                "created",
            ),
            (
                &self.items_deleted,
                "cart.line-item-tax-line.deleted",
                "line_item_tax_line",
                "deleted",
            ),
            (
                &self.methods_created,
                "cart.shipping-method-tax-line.created",
                "shipping_method_tax_line",
                "created",
            ),
            (
                &self.methods_deleted,
                "cart.shipping-method-tax-line.deleted",
                "shipping_method_tax_line",
                "deleted",
            ),
        ] {
            for id in ids {
                events.push(Event {
                    name,
                    data: json!({ "id": id }),
                    metadata: module(object, action),
                    internal: true,
                });
            }
        }
        events
    }
}

/// Inserts the lines (the system provider's, new ids), item lines or method lines.
async fn insert(
    tx: &mut Transaction<'_, Postgres>,
    lines: &[Line],
    methods: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<String>, sqlx::Error> {
    let (table, prefix, owner) = match methods {
        false => ("cart_line_item_tax_line", "calitxl", "item_id"),
        true => (
            "cart_shipping_method_tax_line",
            "casmtxl",
            "shipping_method_id",
        ),
    };
    let mut ids = Vec::new();
    for line in lines {
        let id = new_id(prefix);
        sqlx::query(&format!(
            "insert into {table} (id, description, tax_rate_id, code, rate, provider_id, \
               created_at, updated_at, {owner}) \
             select $1, name, id, code, coalesce(rate, 0), 'system', $3, $3, $2 \
             from tax_rate where id = $4"
        ))
        .bind(&id)
        .bind(&line.owner)
        .bind(now)
        .bind(&line.rate_id)
        .execute(&mut **tx)
        .await?;
        ids.push(id);
    }
    Ok(ids)
}

/// `setTaxLinesForItemsStep`: the cart's tax lines become `items` and `methods` (new rows), and
/// every other live tax line of its live items and shipping methods is soft-deleted. The cart
/// module deletes through the relation (`item: { cart_id }`), which leaves out deleted owners:
/// the lines of a shipping method a newer one replaced stay live (seen in the recorded cases),
/// and so do a deleted item's.
pub async fn set(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
    items: &[Line],
    methods: &[Line],
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Written, sqlx::Error> {
    let items_deleted: Vec<String> = sqlx::query_scalar(
        "update cart_line_item_tax_line t set deleted_at = $2, updated_at = $2 \
         from cart_line_item i \
         where i.id = t.item_id and i.cart_id = $1 and i.deleted_at is null \
           and t.deleted_at is null \
         returning t.id",
    )
    .bind(cart_id)
    .bind(now)
    .fetch_all(&mut **tx)
    .await?;
    let methods_deleted: Vec<String> = sqlx::query_scalar(
        "update cart_shipping_method_tax_line t set deleted_at = $2, updated_at = $2 \
         from cart_shipping_method m \
         where m.id = t.shipping_method_id and m.cart_id = $1 and m.deleted_at is null \
           and t.deleted_at is null \
         returning t.id",
    )
    .bind(cart_id)
    .bind(now)
    .fetch_all(&mut **tx)
    .await?;
    let items_created = insert(tx, items, false, now).await?;
    let methods_created = insert(tx, methods, true, now).await?;
    Ok(Written {
        items_created,
        items_deleted,
        methods_created,
        methods_deleted,
    })
}

/// `upsertTaxLinesForItemsStep` for items or methods that have no tax line yet (just created):
/// the lines are inserted and nothing is deleted.
pub async fn add(
    tx: &mut Transaction<'_, Postgres>,
    items: &[Line],
    methods: &[Line],
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Written, sqlx::Error> {
    Ok(Written {
        items_created: insert(tx, items, false, now).await?,
        methods_created: insert(tx, methods, true, now).await?,
        ..Written::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate(id: &str, region: &str, default: bool, rules: &[(&str, &str)]) -> Rate {
        Rate {
            id: id.into(),
            region_id: region.into(),
            is_default: default,
            is_combinable: false,
            province: false,
            parent_id: None,
            rules: rules
                .iter()
                .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                .collect(),
        }
    }

    fn item(product: &str, kind: Option<&str>) -> Target {
        Target::Item {
            id: "item".into(),
            product_id: Some(product.into()),
            product_type_id: kind.map(Into::into),
        }
    }

    fn ids(rates: Option<Vec<&Rate>>) -> Option<Vec<&str>> {
        rates.map(|r| r.iter().map(|r| r.id.as_str()).collect())
    }

    #[test]
    fn contexts_as_medusa() {
        assert_eq!(context(false, false, Some("it"), None), Some(None));
        assert_eq!(context(true, false, None, None), Some(None));
        assert_eq!(context(true, false, Some(""), None), Some(None));
        assert_eq!(context(false, true, None, None), None);
        let ctx = context(false, true, Some("IT"), Some("IT-MI"))
            .unwrap()
            .unwrap();
        assert_eq!(ctx.country, "it");
        assert_eq!(ctx.province.as_deref(), Some("it-mi"));
        let ctx = context(true, false, Some("it"), Some("")).unwrap().unwrap();
        assert_eq!(ctx.province, None);
        assert_eq!(context(true, false, Some("it"), Some("Ünï")), None);
    }

    #[test]
    fn rules_beat_the_default() {
        let default = rate("default", "it", true, &[]);
        let typed = rate("typed", "it", false, &[("product_type", "clothing")]);
        let product = rate("product", "it", false, &[("product", "tee")]);
        let all = [default.clone(), typed.clone(), product.clone()];
        fn only(r: &[Rate], t: &Target) -> Option<Vec<String>> {
            ids(rates_for(t, r)).map(|v| v.into_iter().map(str::to_owned).collect())
        }
        assert_eq!(
            only(&all, &item("tee", Some("clothing"))),
            Some(vec!["product".to_owned()])
        );
        assert_eq!(
            only(&all, &item("shorts", Some("clothing"))),
            Some(vec!["typed".to_owned()])
        );
        assert_eq!(
            only(&all, &item("shorts", None)),
            Some(vec!["default".to_owned()])
        );
        assert_eq!(only(&[typed.clone()], &item("shorts", None)), Some(vec![]));
        // Two rates with the best score: the order Postgres returns them in would decide.
        let other = rate("other", "it", false, &[("product_type", "clothing")]);
        assert_eq!(only(&[typed, other], &item("tee", Some("clothing"))), None);
    }

    #[test]
    fn combinable_province_rates_take_the_parent_best() {
        let default = rate("default", "it", true, &[]);
        let typed = rate("typed", "it", false, &[("product_type", "clothing")]);
        let mut milan = rate("milan", "it-mi", true, &[]);
        milan.province = true;
        milan.parent_id = Some("it".into());
        milan.is_combinable = true;
        let all = [default.clone(), typed, milan.clone()];
        assert_eq!(
            ids(rates_for(&item("tee", Some("clothing")), &all)),
            Some(vec!["milan", "typed"])
        );
        assert_eq!(
            ids(rates_for(&item("shorts", None), &all)),
            Some(vec!["milan", "default"])
        );
        milan.is_combinable = false;
        assert_eq!(
            ids(rates_for(&item("shorts", None), &[default, milan])),
            Some(vec!["milan"])
        );
        let method = Target::Method {
            id: "m".into(),
            shipping_option_id: Some("so".into()),
        };
        let shipping = rate("ship", "it", false, &[("shipping_option", "so")]);
        assert_eq!(
            ids(rates_for(&method, &[rate("d", "it", true, &[]), shipping])),
            Some(vec!["ship"])
        );
    }
}
