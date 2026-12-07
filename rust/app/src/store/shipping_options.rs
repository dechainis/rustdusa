//! `GET /store/shipping-options?cart_id=...`, as Medusa 2.23 answers it
//! (`@medusajs/medusa/dist/api/store/shipping-options`, `listShippingOptionsForCartWorkflow` in
//! `@medusajs/core-flows`). Notes: `rust/research/shipping-options.md`.
//!
//! What Medusa does, and this port with it:
//! - reads the cart (`404 Cart id not found: <id>` when there is none) and the fulfillment sets
//!   of the stock locations of the cart's sales channel;
//! - lists the shipping options of those fulfillment sets, by `id`, keeping those whose service
//!   zone has a geo zone for the cart's shipping address (`buildGeoZoneConstraintsFromAddress`)
//!   and whose rules hold in the context `{ is_return, enabled_in_store: "true" }`
//!   (`isContextValid`);
//! - prices each one with the pricing module (`calculatePrices`): the price set's prices in the
//!   cart's currency whose rules all match, the most rules first, then the lowest amount; the
//!   region's or the currency's price preference says whether it includes taxes;
//! - adds `amount`, `is_tax_inclusive` and `insufficient_inventory` (an item with managed stock,
//!   no backorders and a shipped inventory item lacking stock at the option's location).
//!
//! The answer is written by the generic reader ([`crate::graph`]) from the workflow's own field
//! list; the price set's prices come from the pricing module through the reader too.
//!
//! Taken here: `cart_id` and `is_return` (`true` or `false`), `limit` and `offset` (validated,
//! then unused by the route) and `fields` adding the option's own columns with `+`, for options
//! with a flat price. Left
//! to Medusa: other `fields` and any other parameter; a cart with a locale (its
//! translations), without a region, sales channel or currency; a postal code when a
//! candidate zone has a `zip` geo zone (its `jsonb` comparison); options priced by their provider
//! (`calculated`); rules on other attributes or with other operators; prices with price lists,
//! quantity tiers, rules other than `region_id eq`, or a tie for the calculated price; and
//! soft-deleted rows on the way (links, locations, zones, variants), whose handling was not
//! checked.

use super::{answerable, is_id, reply};
use crate::{
    Shared,
    fields::{self, Node},
    graph::Graph,
    medusa_http,
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};

/// The fields `listShippingOptionsForCartWorkflow` always asks for, in its order.
const FIELDS: [&str; 23] = [
    "id",
    "name",
    "price_type",
    "service_zone_id",
    "shipping_profile_id",
    "provider_id",
    "data",
    "service_zone.fulfillment_set_id",
    "service_zone.fulfillment_set.type",
    "service_zone.fulfillment_set.location.id",
    "service_zone.fulfillment_set.location.address.*",
    "type.id",
    "type.label",
    "type.description",
    "type.code",
    "provider.id",
    "provider.is_enabled",
    "rules.attribute",
    "rules.value",
    "rules.operator",
    "calculated_price.*",
    "prices.*",
    "prices.price_rules.*",
];

/// The shipping option rule attributes Medusa's context carries, and what the port supports.
const RULE_ATTRIBUTES: [&str; 2] = ["is_return", "enabled_in_store"];

struct Query {
    cart_id: String,
    is_return: bool,
    /// The route's `req.queryConfig.fields`, which the workflow puts before its own.
    fields: Vec<String>,
}

/// The route's own columns a request may add with `+` (`defaultStoreShippingOptionsFields`).
/// The list query config has no defaults (`listTransformQueryConfig`), so without `fields` the
/// route passes none, and `fields=+metadata` passes `["metadata", "id"]`.
const OWN_FIELDS: [&str; 8] = [
    "id",
    "name",
    "price_type",
    "service_zone_id",
    "shipping_profile_id",
    "provider_id",
    "shipping_option_type_id",
    "metadata",
];

fn parse(raw: Option<&str>) -> Option<Query> {
    let mut q = crate::query_filters::parse(raw)?;
    // `createFindParams`: validated, then unused (the route passes no pagination). An `order`
    // must be an allowed field (`prepareListQuery`): left to Medusa.
    crate::query_filters::take_page(&mut q, 20)?;
    let fields = match crate::query_filters::take_text(&mut q, "fields").ok()? {
        None => vec![],
        Some(list) => {
            let mut out: Vec<String> = Vec::new();
            for f in list.split(',').filter(|f| !f.is_empty()) {
                let name = f.strip_prefix(['+', ' '])?;
                if !OWN_FIELDS.contains(&name) {
                    return None;
                }
                if !out.iter().any(|o| o == name) {
                    out.push(name.to_owned());
                }
            }
            if !out.iter().any(|o| o == "id") {
                out.push("id".to_owned());
            }
            out
        }
    };
    let mut q = crate::query_filters::into_plain(q)?;
    let cart_id = q.remove("cart_id").filter(|c| is_id(c))?;
    let is_return = match q.remove("is_return").as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return None,
    };
    q.is_empty().then_some(Query {
        cart_id,
        is_return,
        fields,
    })
}

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let answer = match parse(req.uri().query()) {
        Some(q) if answerable(&state, req.headers()).await => build(&state.db, &q).await,
        _ => Ok(None),
    };
    super::store_depth::or_refuse(
        &state,
        super::store_depth::Read::ShippingOptions,
        req,
        "shipping options",
        answer,
    )
    .await
}

pub(super) struct Cart {
    pub(super) region_id: String,
    pub(super) sales_channel_id: String,
    currency_code: String,
    /// The shipping address, as the workflow passes it to the fulfillment module.
    pub(super) address: Address,
}

/// The parts of the shipping address that pick geo zones, each `None` when absent or empty
/// (Medusa's `isPresent`).
#[derive(Default)]
pub(super) struct Address {
    pub(super) country_code: Option<String>,
    pub(super) province_code: Option<String>,
    city: Option<String>,
    postal_expression: Option<String>,
}

async fn build(db: &PgPool, q: &Query) -> Result<Option<Response>, sqlx::Error> {
    let Some(cart) = cart(db, &q.cart_id).await? else {
        return Ok(None);
    };
    let Some(cart) = cart else {
        return Ok(Some(medusa_http::not_found(format!(
            "Cart id not found: {}",
            q.cart_id
        ))));
    };
    let Some(sets) = fulfillment_sets(db, &cart.sales_channel_id).await? else {
        return Ok(None);
    };
    let Some(options) = options(db, &sets, &cart.address, q.is_return).await? else {
        return Ok(None);
    };

    let (prices, locations) =
        tokio::try_join!(prices(db, &options, &cart), locations(db, &options))?;
    let (Some((calculated, price_sets)), Some(locations)) = (prices, locations) else {
        return Ok(None);
    };
    let Some(short) = short_of_stock(db, &q.cart_id, &locations).await? else {
        return Ok(None);
    };

    // The price set's prices, as the pricing module writes them under the price set.
    let set_ids: Vec<String> = options.iter().map(|o| price_sets[o].clone()).collect();
    let mut set_node = Node::default();
    set_node.children.push((
        "prices".to_owned(),
        fields::tree(&["*".to_owned(), "price_rules.*".to_owned()]),
    ));
    let Some(sets_read) = Graph::new(db, "pricing")
        .fetch("PriceSet", &set_ids, &set_node)
        .await?
    else {
        return Ok(None);
    };
    let mut prices_of_set: HashMap<String, Value> = HashMap::new();
    for (id, set) in set_ids.iter().zip(&sets_read) {
        let Some(list) = set.get("prices") else {
            return Ok(None);
        };
        prices_of_set.insert(id.clone(), list.clone());
    }
    if sets_read.len() != set_ids.len() {
        return Ok(None);
    }

    let mut price_values = HashMap::new();
    let mut calculated_values = HashMap::new();
    let mut amounts = HashMap::new();
    let mut inclusive = HashMap::new();
    let mut insufficient = HashMap::new();
    for o in &options {
        let set = &price_sets[o];
        let price = &calculated[set];
        price_values.insert(o.clone(), prices_of_set[set].clone());
        amounts.insert(o.clone(), price["calculated_amount"].clone());
        inclusive.insert(
            o.clone(),
            Value::Bool(price["is_calculated_price_tax_inclusive"] == true),
        );
        calculated_values.insert(o.clone(), price.clone());
        insufficient.insert(o.clone(), Value::Bool(short.contains(&locations[o])));
    }

    // `deduplicate([...fields, ...the workflow's])`.
    let mut fields: Vec<String> = q.fields.clone();
    for f in FIELDS {
        if !fields.iter().any(|x| x == f) {
            fields.push(f.to_string());
        }
    }
    let node = fields::tree(&fields);
    let Some(list) = Graph::new(db, "fulfillment")
        .with_computed("ShippingOption", "calculated_price", calculated_values)
        .with_computed("ShippingOption", "prices", price_values)
        .with_appended("ShippingOption", "amount", amounts)
        .with_appended("ShippingOption", "is_tax_inclusive", inclusive)
        .with_appended("ShippingOption", "insufficient_inventory", insufficient)
        .fetch("ShippingOption", &options, &node)
        .await?
    else {
        return Ok(None);
    };
    if list.len() != options.len() {
        return Ok(None);
    }
    Ok(reply(StatusCode::OK, json!({ "shipping_options": list })))
}

/// The cart as the workflow needs it: `Ok(Some(None))` when there is no such cart (Medusa's
/// 404), `Ok(None)` when it holds something left to Medusa.
pub(super) async fn cart(db: &PgPool, id: &str) -> Result<Option<Option<Cart>>, sqlx::Error> {
    let row = sqlx::query(
        "select c.region_id, c.sales_channel_id, c.currency_code, c.locale, \
         c.shipping_address_id, a.id as address_id, a.country_code, a.province, a.city, \
         a.postal_code \
         from cart c left join cart_address a on a.id = c.shipping_address_id \
           and a.deleted_at is null \
         where c.id = $1 and c.deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(Some(None));
    };
    let get = |name: &str| row.get::<Option<String>, _>(name);
    let (Some(region_id), Some(sales_channel_id), Some(currency_code)) = (
        get("region_id"),
        get("sales_channel_id"),
        get("currency_code"),
    ) else {
        return Ok(None);
    };
    // Translations are applied for a cart's locale; prices are matched on a lower-case code.
    if get("locale").is_some() || currency_code != currency_code.to_lowercase() {
        return Ok(None);
    }
    let present = |name: &str| get(name).filter(|v| !v.is_empty());
    let address = match (get("shipping_address_id"), get("address_id")) {
        (None, _) => Address::default(),
        (Some(_), None) => return Ok(None),
        (Some(_), Some(_)) => Address {
            country_code: present("country_code"),
            province_code: present("province"),
            city: present("city"),
            postal_expression: present("postal_code"),
        },
    };
    Ok(Some(Some(Cart {
        region_id,
        sales_channel_id,
        currency_code,
        address,
    })))
}

/// The fulfillment sets of the stock locations of the sales channel, or `None` when the channel
/// is gone, has none, or a link, location or set on the way is soft-deleted.
pub(super) async fn fulfillment_sets(
    db: &PgPool,
    channel: &str,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    let channel_live: Option<bool> =
        sqlx::query_scalar("select deleted_at is null from sales_channel where id = $1")
            .bind(channel)
            .fetch_optional(db)
            .await?;
    if channel_live != Some(true) {
        return Ok(None);
    }
    let rows = sqlx::query(
        "select (scl.deleted_at is not null or sl.id is null or sl.deleted_at is not null) as bad_location, \
         lfs.fulfillment_set_id, \
         (lfs.id is not null and (lfs.deleted_at is not null or fs.id is null \
           or fs.deleted_at is not null)) as bad_set \
         from sales_channel_stock_location scl \
         left join stock_location sl on sl.id = scl.stock_location_id \
         left join location_fulfillment_set lfs on lfs.stock_location_id = scl.stock_location_id \
         left join fulfillment_set fs on fs.id = lfs.fulfillment_set_id \
         where scl.sales_channel_id = $1",
    )
    .bind(channel)
    .fetch_all(db)
    .await?;
    let mut sets = Vec::new();
    for r in &rows {
        if r.get::<bool, _>("bad_location") || r.get::<bool, _>("bad_set") {
            return Ok(None);
        }
        if let Some(set) = r.get::<Option<String>, _>("fulfillment_set_id")
            && !sets.contains(&set)
        {
            sets.push(set);
        }
    }
    Ok((!sets.is_empty()).then_some(sets))
}

/// The ids of the shipping options Medusa lists, by `id`, or `None` when one of them needs what
/// is left to Medusa.
pub(super) async fn options(
    db: &PgPool,
    sets: &[String],
    address: &Address,
    is_return: bool,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    // `buildGeoZoneConstraintsFromAddress`: one constraint per level the address has (zip,
    // city, province, country), each with the address's parts that are present; a zone matches
    // when one of its live geo zones meets one constraint. With no constraint, every zone.
    // `postal_expression` is `jsonb`, compared by the ORM in a way not checked here: an address
    // with a postal code is answered only when no candidate zone has a `zip` geo zone, so the
    // zip constraint cannot match.
    let a = address;
    let filtered = a.postal_expression.is_some()
        || a.city.is_some()
        || a.province_code.is_some()
        || a.country_code.is_some();
    // Every live option of these sets, whether its zone matches the address, and what is not
    // checked here: a deleted zone, a deleted geo zone in it, or a zip geo zone.
    let rows = sqlx::query(
        "select so.id, so.price_type, \
         sz.deleted_at is not null \
           or exists (select 1 from geo_zone g where g.service_zone_id = sz.id \
                      and g.deleted_at is not null) \
           or ($5 and exists (select 1 from geo_zone g where g.service_zone_id = sz.id \
                      and g.deleted_at is null and g.type = 'zip')) as unchecked, \
         (not $6 or exists (select 1 from geo_zone g where g.service_zone_id = sz.id \
            and g.deleted_at is null and ( \
              ($4::text is not null and g.type = 'city' and g.city = $4 \
                and ($2::text is null or g.country_code = $2) \
                and ($3::text is null or g.province_code = $3)) \
              or ($3::text is not null and g.type = 'province' and g.province_code = $3 \
                and ($2::text is null or g.country_code = $2)) \
              or ($2::text is not null and g.type = 'country' and g.country_code = $2)))) as in_zone \
         from shipping_option so join service_zone sz on sz.id = so.service_zone_id \
         where so.deleted_at is null and sz.fulfillment_set_id = any($1) \
         order by so.id asc",
    )
    .bind(sets)
    .bind(&a.country_code)
    .bind(&a.province_code)
    .bind(&a.city)
    .bind(a.postal_expression.is_some())
    .bind(filtered)
    .fetch_all(db)
    .await?;
    if rows.iter().any(|r| r.get::<bool, _>("unchecked")) {
        return Ok(None);
    }
    let candidates: Vec<(String, String)> = rows
        .iter()
        .filter(|r| r.get::<bool, _>("in_zone"))
        .map(|r| (r.get("id"), r.get("price_type")))
        .collect();
    let ids: Vec<String> = candidates.iter().map(|(id, _)| id.clone()).collect();

    let rules = sqlx::query(
        "select shipping_option_id, attribute, operator, value from shipping_option_rule \
         where deleted_at is null and shipping_option_id = any($1)",
    )
    .bind(&ids)
    .fetch_all(db)
    .await?;
    let mut failing: HashSet<String> = HashSet::new();
    let context = |attribute: &str| match attribute {
        "is_return" => {
            if is_return {
                "true"
            } else {
                "false"
            }
        }
        _ => "true",
    };
    for r in &rules {
        let attribute: String = r.get("attribute");
        let operator: String = r.get("operator");
        let Some(Value::String(value)) = r.get::<Option<Value>, _>("value") else {
            return Ok(None);
        };
        if !RULE_ATTRIBUTES.contains(&attribute.as_str()) {
            return Ok(None);
        }
        let holds = match operator.as_str() {
            "eq" => context(&attribute) == value,
            "ne" => context(&attribute) != value,
            _ => return Ok(None),
        };
        if !holds {
            failing.insert(r.get("shipping_option_id"));
        }
    }
    let mut out = Vec::new();
    for (id, price_type) in candidates {
        if failing.contains(&id) {
            continue;
        }
        if price_type != "flat" {
            return Ok(None);
        }
        out.push(id);
    }
    Ok(Some(out))
}

/// The calculated price of each option's price set (by price set id) and each option's price
/// set, or `None` when the prices need what is left to Medusa.
#[allow(clippy::type_complexity)]
pub(super) async fn prices(
    db: &PgPool,
    options: &[String],
    cart: &Cart,
) -> Result<Option<(HashMap<String, Value>, HashMap<String, String>)>, sqlx::Error> {
    let links = sqlx::query(
        "select l.shipping_option_id, l.price_set_id, s.id is not null and s.deleted_at is null as live \
         from shipping_option_price_set l left join price_set s on s.id = l.price_set_id \
         where l.deleted_at is null and l.shipping_option_id = any($1)",
    )
    .bind(options)
    .fetch_all(db)
    .await?;
    let mut set_of: HashMap<String, String> = HashMap::new();
    for r in &links {
        if !r.get::<bool, _>("live")
            || set_of
                .insert(r.get("shipping_option_id"), r.get("price_set_id"))
                .is_some()
        {
            return Ok(None);
        }
    }
    if set_of.len() != options.len() {
        return Ok(None);
    }
    let sets: Vec<String> = set_of.values().cloned().collect();
    if sets.iter().collect::<HashSet<_>>().len() != sets.len() {
        return Ok(None);
    }

    // The candidates of Medusa's pricing query: the currency's live prices for quantity 1.
    let candidates = sqlx::query(
        "select p.id, p.price_set_id, p.amount::text as amount, p.raw_amount, \
         p.min_quantity is not null or p.max_quantity is not null as tiered, \
         p.price_list_id is not null as listed, p.rules_count, \
         (select count(*) from price_rule r where r.price_id = p.id and r.deleted_at is null) as live_rules, \
         (select count(*) from price_rule r where r.price_id = p.id and r.deleted_at is null \
            and not (r.attribute = 'region_id' and r.operator = 'eq')) as other_rules, \
         (select count(*) from price_rule r where r.price_id = p.id and r.deleted_at is null \
            and r.attribute = 'region_id' and r.value = $3) as region_rules \
         from price p \
         where p.price_set_id = any($1) and p.currency_code = $2 and p.deleted_at is null \
           and (p.min_quantity <= 1 or p.min_quantity is null) \
         order by p.price_set_id, p.rules_count desc, p.amount asc",
    )
    .bind(&sets)
    .bind(&cart.currency_code)
    .bind(&cart.region_id)
    .fetch_all(db);
    let preferences = sqlx::query(
        "select attribute, is_tax_inclusive from price_preference where deleted_at is null \
         and ((attribute = 'region_id' and value = $1) or (attribute = 'currency_code' and value = $2)) \
         order by id asc",
    )
    .bind(&cart.region_id)
    .bind(&cart.currency_code)
    .fetch_all(db);
    let (candidates, preferences) = tokio::try_join!(candidates, preferences)?;
    let preference = |attribute: &str| {
        preferences
            .iter()
            .find(|p| p.get::<String, _>("attribute") == attribute)
            .map(|p| p.get::<bool, _>("is_tax_inclusive"))
    };
    let (region_pref, currency_pref) = (preference("region_id"), preference("currency_code"));

    // Per price set, the matching prices in Medusa's order (most rules, lowest amount).
    let mut matching: HashMap<String, Vec<&sqlx::postgres::PgRow>> = HashMap::new();
    for r in &candidates {
        let rules_count = i64::from(r.get::<i32, _>("rules_count"));
        if r.get::<bool, _>("tiered")
            || r.get::<bool, _>("listed")
            || r.get::<i64, _>("other_rules") > 0
            || r.get::<i64, _>("live_rules") != rules_count
        {
            return Ok(None);
        }
        if rules_count == 0 || r.get::<i64, _>("region_rules") == rules_count {
            matching.entry(r.get("price_set_id")).or_default().push(r);
        }
    }

    let mut out = HashMap::new();
    for set in &sets {
        let Some(list) = matching.get(set) else {
            return Ok(None);
        };
        let first = list[0];
        let amount_text: String = first.get("amount");
        // Two prices Postgres may return in either order.
        if let Some(second) = list.get(1)
            && second.get::<i32, _>("rules_count") == first.get::<i32, _>("rules_count")
            && second.get::<String, _>("amount") == amount_text
        {
            return Ok(None);
        }
        let Some(amount) = super::js_number(&amount_text) else {
            return Ok(None);
        };
        let region_rule = first.get::<i64, _>("region_rules") > 0;
        let tax_inclusive = match (region_rule, region_pref, currency_pref) {
            (true, Some(region), _) => region,
            (_, _, Some(currency)) => currency,
            _ => false,
        };
        let raw: Value = first.get::<Option<Value>, _>("raw_amount").into();
        let price_ref = json!({
            "id": first.get::<String, _>("id"),
            "price_list_id": null,
            "price_list_type": null,
            "min_quantity": null,
            "max_quantity": null,
        });
        out.insert(
            set.clone(),
            json!({
                "id": set,
                "is_calculated_price_price_list": false,
                "is_calculated_price_tax_inclusive": tax_inclusive,
                "calculated_amount": amount,
                "raw_calculated_amount": raw,
                "is_original_price_price_list": false,
                "is_original_price_tax_inclusive": tax_inclusive,
                "original_amount": amount,
                "raw_original_amount": raw,
                "currency_code": cart.currency_code,
                "calculated_price": price_ref,
                "original_price": price_ref,
            }),
        );
    }
    Ok(Some((out, set_of)))
}

/// Each option's stock location (`service_zone.fulfillment_set.location.id`), or `None` when a
/// fulfillment set has no live location or several.
async fn locations(
    db: &PgPool,
    options: &[String],
) -> Result<Option<HashMap<String, String>>, sqlx::Error> {
    let rows = sqlx::query(
        "select so.id, l.stock_location_id from shipping_option so \
         join service_zone sz on sz.id = so.service_zone_id \
         left join location_fulfillment_set l on l.fulfillment_set_id = sz.fulfillment_set_id \
           and l.deleted_at is null \
         where so.id = any($1)",
    )
    .bind(options)
    .fetch_all(db)
    .await?;
    let mut out = HashMap::new();
    for r in &rows {
        let Some(location) = r.get::<Option<String>, _>("stock_location_id") else {
            return Ok(None);
        };
        if out.insert(r.get::<String, _>("id"), location).is_some() {
            return Ok(None);
        }
    }
    Ok((out.len() == options.len()).then_some(out))
}

/// The stock locations among `locations` where an item of the cart is short
/// (`insufficient_inventory`), or `None` when an item needs what is left to Medusa.
async fn short_of_stock(
    db: &PgPool,
    cart_id: &str,
    locations: &HashMap<String, String>,
) -> Result<Option<HashSet<String>>, sqlx::Error> {
    let wanted: Vec<String> = locations
        .values()
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    // Per item that counts (managed stock, no backorders) and inventory item that is shipped:
    // whether it is short at each location. A deleted variant or inventory item, or a level
    // without its exact quantities, is left to Medusa.
    let rows = sqlx::query(
        "select i.variant_id is not null as has_variant_id, \
         (v.id is null or v.deleted_at is not null) as gone_variant, \
         coalesce(v.manage_inventory and not v.allow_backorder, false) as counts, \
         pvii.inventory_item_id, \
         (pvii.inventory_item_id is not null and (ii.id is null or ii.deleted_at is not null)) as gone_item, \
         coalesce(ii.requires_shipping, false) as shipped, \
         loc.location, \
         lvl.id is not null as has_level, \
         (lvl.id is not null and (lvl.raw_stocked_quantity is null or lvl.raw_reserved_quantity is null)) as no_raw, \
         ((lvl.raw_stocked_quantity->>'value')::numeric - (lvl.raw_reserved_quantity->>'value')::numeric) \
           < i.quantity as short \
         from cart_line_item i \
         left join product_variant v on v.id = i.variant_id \
         left join product_variant_inventory_item pvii on pvii.variant_id = v.id \
           and pvii.deleted_at is null \
         left join inventory_item ii on ii.id = pvii.inventory_item_id \
         cross join unnest($2::text[]) as loc(location) \
         left join inventory_level lvl on lvl.inventory_item_id = ii.id \
           and lvl.location_id = loc.location and lvl.deleted_at is null \
         where i.cart_id = $1 and i.deleted_at is null",
    )
    .bind(cart_id)
    .bind(&wanted)
    .fetch_all(db)
    .await?;
    let mut short = HashSet::new();
    for r in &rows {
        // A line item without a variant is not counted; one whose variant was deleted is
        // left to Medusa (it reads the variant through a link that filters it out).
        if r.get::<bool, _>("gone_variant") {
            if r.get::<bool, _>("has_variant_id") {
                return Ok(None);
            }
            continue;
        }
        if !r.get::<bool, _>("counts") {
            continue;
        }
        if r.get::<bool, _>("gone_item") || r.get::<bool, _>("no_raw") {
            return Ok(None);
        }
        if r.get::<Option<String>, _>("inventory_item_id").is_none() || !r.get::<bool, _>("shipped")
        {
            continue;
        }
        let location: String = r.get("location");
        let is_short =
            !r.get::<bool, _>("has_level") || r.get::<Option<bool>, _>("short").unwrap_or(true);
        if is_short {
            short.insert(location);
        }
    }
    Ok(Some(short))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_a_cart_and_is_return() {
        let q = parse(Some("cart_id=cart_1")).unwrap();
        assert_eq!((q.cart_id.as_str(), q.is_return), ("cart_1", false));
        assert!(
            parse(Some("cart_id=cart_1&is_return=true"))
                .unwrap()
                .is_return
        );
        assert!(
            !parse(Some("cart_id=cart_1&is_return=false"))
                .unwrap()
                .is_return
        );
    }

    #[test]
    fn leaves_the_rest_to_medusa() {
        assert!(parse(None).is_none());
        assert!(parse(Some("cart_id=")).is_none());
        assert!(parse(Some("cart_id=cart_1&is_return=1")).is_none());
        assert!(parse(Some("cart_id=cart_1&fields=metadata")).is_none());
        assert!(parse(Some("cart_id=cart_1&order=name")).is_none());
        assert!(parse(Some("cart_id=cart_1&fields=%2Bdata")).is_none());
        // Validated and unused by the route; `+` adds one of the option's own columns first.
        assert!(parse(Some("cart_id=cart_1&limit=1&offset=2")).is_some());
        let q = parse(Some("cart_id=cart_1&fields=%2Bmetadata")).unwrap();
        assert_eq!(q.fields, ["metadata", "id"]);
    }

    #[test]
    fn the_workflow_fields_make_one_tree() {
        let node = fields::tree(&FIELDS.iter().map(|f| f.to_string()).collect::<Vec<_>>());
        let zone = node.child("service_zone").unwrap();
        assert_eq!(zone.fields, ["fulfillment_set_id"]);
        assert!(node.child("calculated_price").unwrap().star());
    }
}
