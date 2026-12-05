//! An order as the order module returns it, with its totals: Medusa 2.23's `formatOrder`
//! (`@medusajs/order/dist/utils/transform-order.js`) with `includeTotals`, which runs
//! `decorateCartTotals` (`@medusajs/utils/dist/totals/cart`) on the order and then
//! `createRawPropertiesFromBigNumber`. There is no `decorateOrderTotals` in 2.23: the order is
//! decorated by the cart's function, whose item totals read the order item's quantities
//! (`detail`): returned quantities lower the current totals, `refundable_total` and the
//! `fulfilled_total`, `shipped_total`, ... per item and per order. Tested against
//! `order-totals-golden.json`, which Medusa's own `formatOrder` produced
//! (`reference/src/scripts/dump-order-totals-golden.js`), key order included.
//!
//! The input is the order as the module's repository reads it, serialized: `items` are
//! `order_item` rows (the version's quantities) with their `order_line_item` under `item`,
//! `shipping_methods` are `order_shipping` rows with their method under `shipping_method`, and
//! `summary` is the list of `order_summary` rows. [`format_order`] returns what the module
//! answers: each item is the line item with the order item's quantity and prices merged in and
//! the order item itself as `detail`; each shipping method carries its version row as `detail`;
//! `summary` is the first row's `totals`.
//!
//! What JavaScript does with Medusa's `BigNumber` class is followed step by step, because it
//! decides keys and their order: `transformPropertiesToBigNumber` turns every `raw_x` into a big
//! number at `x` (in place, or appended); totals are assigned onto the objects (`Object.assign`:
//! known keys keep their place, new ones are appended); `createRawPropertiesFromBigNumber` writes
//! `raw_x` next to every big number (in place, or appended); `JSON.stringify` writes a big number
//! as `toNumber()`, 0 within `MEDUSA_EPSILON`. Arithmetic is [`crate::decimal`]'s, in Medusa's
//! order of operations.
//!
//! `None` (the caller forwards the request) where JavaScript would throw or print something this
//! port does not write: a value bignumber.js cannot read, a raw value that is not a string, a
//! division by zero other than the one below, a number JavaScript prints with an exponent.
//!
//! One quirk is ported as it is: an item of quantity 0 divides its discount by 0, so its
//! `refundable_total` is `NaN`, written as `null` with a raw value of `"NaN"`.

use crate::decimal::Dec;
use serde_json::{Map, Value};

/// The key of the object that stands for a big number while the order is decorated: its value
/// is the index of the number in [`Ctx::bigs`]. No real key starts with a NUL byte.
const BIG: &str = "\u{0}bignumber";

/// Medusa's `BigNumber`: the exact value (`None` for `NaN`) and its `raw_` object.
struct Big {
    value: Option<Dec>,
    raw: Map<String, Value>,
}

#[derive(Default)]
struct Ctx {
    bigs: Vec<Big>,
}

type Obj = Map<String, Value>;

impl Ctx {
    fn push(&mut self, big: Big) -> Value {
        self.bigs.push(big);
        let mut m = Map::new();
        m.insert(BIG.to_owned(), Value::from(self.bigs.len() - 1));
        Value::Object(m)
    }

    fn index(v: &Value) -> Option<usize> {
        match v {
            Value::Object(m) if m.len() == 1 => m.get(BIG)?.as_u64().map(|i| i as usize),
            _ => None,
        }
    }

    /// `new BigNumber(<bignumber.js value>)`: the raw value is `toPrecision(20)`.
    fn computed(&mut self, value: Dec) -> Option<Value> {
        let mut raw = Map::new();
        raw.insert("value".into(), Value::String(value.to_raw()?));
        raw.insert("precision".into(), Value::from(20));
        Some(self.push(Big {
            value: Some(value),
            raw,
        }))
    }

    fn nan(&mut self) -> Value {
        let mut raw = Map::new();
        raw.insert("value".into(), Value::String("NaN".into()));
        raw.insert("precision".into(), Value::from(20));
        self.push(Big { value: None, raw })
    }

    /// `new BigNumber(value)` for what a `raw_` key holds or a total that is already a big
    /// number. `None` where the constructor throws or reads a value this port does not.
    fn construct(&mut self, value: &Value) -> Option<Value> {
        if let Some(i) = Self::index(value) {
            // `Object.assign(this, rawValue)`: a copy.
            let big = Big {
                value: self.bigs[i].value.clone(),
                raw: self.bigs[i].raw.clone(),
            };
            return Some(self.push(big));
        }
        match value {
            Value::String(s) => self.computed(Dec::parse(s)?),
            Value::Number(n) => self.computed(Dec::parse(&n.to_string())?),
            // `isBigNumber`: an object with `value`; the raw value keeps its keys, with
            // `precision` defaulted to 20.
            Value::Object(m) if m.contains_key("value") => {
                let dec = match &m["value"] {
                    Value::String(s) => Dec::parse(s)?,
                    Value::Number(n) => Dec::parse(&n.to_string())?,
                    _ => return None,
                };
                let mut raw = m.clone();
                if raw.get("precision").is_none_or(Value::is_null) {
                    raw.insert("precision".into(), Value::from(20));
                }
                Some(self.push(Big {
                    value: Some(dec),
                    raw,
                }))
            }
            _ => None,
        }
    }

    /// `MathBN.convert`: `null` and a missing value are 0. `None` for `NaN` or what
    /// bignumber.js would not read.
    fn num(&self, v: Option<&Value>) -> Option<Dec> {
        let Some(v) = v else {
            return Some(Dec::zero());
        };
        if let Some(i) = Self::index(v) {
            return self.bigs[i].value.clone();
        }
        match v {
            Value::Null => Some(Dec::zero()),
            Value::String(s) => Dec::parse(s),
            Value::Number(n) => Dec::parse(&n.to_string()),
            Value::Object(m) if m.get("value").is_some_and(|x| !x.is_null()) => {
                self.num(m.get("value"))
            }
            _ => None,
        }
    }
}

/// JavaScript's truthiness of a JSON value (a big number object is truthy).
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `formatOrder(order, { entity: Order, includeTotals })` for one order read by the module's
/// repository; `currency_digits` are the order currency's decimal digits (Medusa's
/// `defaultCurrencies`), `None` when Medusa does not know the currency.
pub fn format_order(
    mut order: Obj,
    include_totals: bool,
    currency_digits: Option<u32>,
) -> Option<Obj> {
    let mut ctx = Ctx::default();
    if let Some(items) = order.get_mut("items") {
        let Value::Array(items) = items else {
            return None;
        };
        for item in items.iter_mut() {
            *item = Value::Object(format_item(item.as_object()?)?);
        }
    }
    if let Some(methods) = order.get_mut("shipping_methods").filter(|v| !v.is_null()) {
        let Value::Array(methods) = methods else {
            return None;
        };
        for method in methods.iter_mut() {
            *method = Value::Object(format_shipping_method(method.as_object()?)?);
        }
    }
    if truthy(order.get("summary")) {
        match order["summary"].get(0).and_then(|s| s.get("totals")) {
            Some(totals) => {
                let totals = totals.clone();
                order.insert("summary".into(), totals);
            }
            // `summary?.[0]?.totals` is undefined: `JSON.stringify` leaves the key out.
            None => {
                order.shift_remove("summary");
            }
        }
    }
    let mut order = Value::Object(order);
    if include_totals {
        transform(&mut ctx, &mut order)?;
        decorate(&mut ctx, order.as_object_mut()?, currency_digits)?;
    }
    create_raw(&ctx, &mut order)?;
    to_numbers(&ctx, &mut order)?;
    match order {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// An `order_item` row with its line item under `item`, as `formatOrder` merges them.
fn format_item(order_item: &Obj) -> Option<Obj> {
    let line = order_item.get("item")?.as_object()?;
    let mut detail = order_item.clone();
    detail.shift_remove("order");
    detail.shift_remove("item");
    let pick = |key: &str| -> Option<Value> {
        let own = detail.get(key)?;
        Some(if own.is_null() {
            line.get(key).cloned().unwrap_or(Value::Null)
        } else {
            own.clone()
        })
    };
    let mut out = line.clone();
    out.insert("quantity".into(), detail.get("quantity")?.clone());
    out.insert("raw_quantity".into(), detail.get("raw_quantity")?.clone());
    for key in [
        "unit_price",
        "raw_unit_price",
        "compare_at_unit_price",
        "raw_compare_at_unit_price",
        "metadata",
    ] {
        out.insert(key.into(), pick(key)?);
    }
    out.insert(
        "line_item_metadata".into(),
        line.get("metadata").cloned().unwrap_or(Value::Null),
    );
    out.insert("detail".into(), Value::Object(detail));
    Some(out)
}

/// An `order_shipping` row with its method under `shipping_method`, as `formatOrder` merges
/// them.
fn format_shipping_method(row: &Obj) -> Option<Obj> {
    if row.contains_key("detail") {
        return Some(row.clone());
    }
    let mut out = row.get("shipping_method")?.as_object()?.clone();
    let mut detail = row.clone();
    for key in ["shipping_method", "order", "return", "claim", "exchange"] {
        detail.shift_remove(key);
    }
    out.insert("order_id".into(), row.get("order_id")?.clone());
    out.insert("detail".into(), Value::Object(detail));
    Some(out)
}

/// `transformPropertiesToBigNumber`: every non-null `raw_x` becomes a big number at `x`.
fn transform(ctx: &mut Ctx, v: &mut Value) -> Option<()> {
    match v {
        Value::Array(a) => a.iter_mut().try_for_each(|x| transform(ctx, x)),
        Value::Object(_) if Ctx::index(v).is_none() => {
            let Value::Object(m) = v else { return None };
            let keys: Vec<String> = m.keys().cloned().collect();
            for key in keys {
                let Some(value) = m.get(&key).filter(|x| !x.is_null()).cloned() else {
                    continue;
                };
                if let Some(name) = key.strip_prefix("raw_") {
                    let big = ctx.construct(&value)?;
                    m.insert(name.to_owned(), big);
                    continue;
                }
                transform(ctx, m.get_mut(&key)?)?;
            }
            Some(())
        }
        _ => Some(()),
    }
}

/// `createRawPropertiesFromBigNumber`: `raw_x` next to every big number `x`, its value trimmed
/// of trailing zeros.
fn create_raw(ctx: &Ctx, v: &mut Value) -> Option<()> {
    match v {
        Value::Array(a) => a.iter_mut().try_for_each(|x| create_raw(ctx, x)),
        Value::Object(_) if Ctx::index(v).is_none() => {
            let Value::Object(m) = v else { return None };
            let keys: Vec<String> = m.keys().cloned().collect();
            for key in keys {
                let Some(value) = m.get(&key).filter(|x| !x.is_null()) else {
                    continue;
                };
                if let Some(i) = Ctx::index(value) {
                    let mut raw = ctx.bigs[i].raw.clone();
                    let Some(Value::String(text)) = raw.get("value") else {
                        return None;
                    };
                    let trimmed = trim_zeros(text);
                    raw.insert("value".into(), Value::String(trimmed));
                    m.insert(format!("raw_{key}"), Value::Object(raw));
                    continue;
                }
                create_raw(ctx, m.get_mut(&key)?)?;
            }
            Some(())
        }
        _ => Some(()),
    }
}

/// `trimZeros` of `@medusajs/utils`.
fn trim_zeros(value: &str) -> String {
    let mut parts = value.split('.');
    let whole = parts.next().unwrap_or("");
    match parts.next() {
        Some(fraction) if !fraction.is_empty() => {
            let (decimal, exp) = match fraction.split_once('e') {
                Some((d, e)) => (d, format!("e{e}")),
                None => (fraction, String::new()),
            };
            let decimal = decimal.trim_end_matches('0');
            if decimal.is_empty() {
                format!("{whole}{exp}")
            } else {
                format!("{whole}.{decimal}{exp}")
            }
        }
        _ => whole.to_owned(),
    }
}

/// `JSON.stringify` of the big numbers: `toJSON()`, a number (0 within `MEDUSA_EPSILON`), and
/// `NaN` as `null`.
fn to_numbers(ctx: &Ctx, v: &mut Value) -> Option<()> {
    if let Some(i) = Ctx::index(v) {
        *v = match &ctx.bigs[i].value {
            Some(d) => d.to_json()?,
            None => Value::Null,
        };
        return Some(());
    }
    match v {
        Value::Array(a) => a.iter_mut().try_for_each(|x| to_numbers(ctx, x)),
        Value::Object(m) => m.values_mut().try_for_each(|x| to_numbers(ctx, x)),
        _ => Some(()),
    }
}

fn div(a: &Dec, b: &Dec) -> Option<Dec> {
    a.div(b)
}

/// The sum of the rates of `tax_lines`, over 100.
fn tax_rate(ctx: &Ctx, line: &Obj) -> Option<(Vec<Dec>, Dec)> {
    let mut rates = Vec::new();
    if let Some(Value::Array(lines)) = line.get("tax_lines") {
        for l in lines {
            rates.push(ctx.num(l.get("rate"))?);
        }
    }
    let sum = rates.iter().fold(Dec::zero(), |s, r| s.add(r));
    Some((rates, div(&sum, &Dec::from(100))?))
}

/// `calculateTaxTotal` (not tax inclusive), setting `total` or `subtotal` on each tax line when
/// asked.
fn tax_total(
    ctx: &mut Ctx,
    line: &mut Obj,
    rates: &[Dec],
    taxable: &Dec,
    set: Option<&str>,
) -> Option<Dec> {
    let mut total = Dec::zero();
    for (i, rate) in rates.iter().enumerate() {
        let amount = taxable.mul(&div(rate, &Dec::from(100))?);
        if let Some(field) = set {
            let big = ctx.computed(amount.clone())?;
            line.get_mut("tax_lines")?
                .get_mut(i)?
                .as_object_mut()?
                .insert(field.to_owned(), big);
        }
        total = total.add(&amount);
    }
    Some(total)
}

struct Adjustments {
    total: Dec,
    subtotal: Dec,
    tax_total: Dec,
    subtotal_per_item: Dec,
}

/// `calculateAdjustmentTotal`, setting each adjustment's own `subtotal` and `total`.
fn adjustments(
    ctx: &mut Ctx,
    line: &mut Obj,
    rate: &Dec,
    quantity: Option<&Dec>,
) -> Option<Adjustments> {
    let one = Dec::from(1);
    let (mut subtotal, mut total, mut tax) = (Dec::zero(), Dec::zero(), Dec::zero());
    let count = match line.get("adjustments") {
        Some(Value::Array(a)) => a.len(),
        Some(Value::Null) | None => 0,
        Some(_) => return None,
    };
    for i in 0..count {
        let adj = line["adjustments"][i].as_object()?;
        let Some(amount_value) = adj.get("amount").cloned() else {
            continue;
        };
        let amount = ctx.num(Some(&amount_value))?;
        let inclusive = truthy(adj.get("is_tax_inclusive"));
        // Not inclusive: the adjustment's subtotal is its `amount` itself (copied by
        // `new BigNumber`); inclusive: computed.
        let (adj_subtotal, subtotal_big) = if inclusive {
            let s = div(&amount, &one.add(rate))?;
            let big = ctx.computed(s.clone())?;
            (s, big)
        } else {
            let big = match Ctx::index(&amount_value) {
                Some(_) => ctx.construct(&amount_value)?,
                None => ctx.computed(amount.clone())?,
            };
            (amount, big)
        };
        let adj_tax = adj_subtotal.mul(rate);
        let adj_total = adj_subtotal.add(&adj_tax);
        subtotal = subtotal.add(&adj_subtotal);
        tax = tax.add(&adj_tax);
        total = total.add(&adj_total);
        let total_big = ctx.computed(adj_total)?;
        let adj = line.get_mut("adjustments")?.get_mut(i)?.as_object_mut()?;
        adj.insert("subtotal".into(), subtotal_big);
        adj.insert("total".into(), total_big);
    }
    // `item?.quantity || 1`: an item's big number is truthy even when 0.
    let quantity = quantity.cloned().unwrap_or(one);
    let subtotal_per_item = if quantity.is_zero() {
        Dec::zero()
    } else {
        div(&subtotal, &quantity)?
    };
    Some(Adjustments {
        total,
        subtotal,
        tax_total: tax,
        subtotal_per_item,
    })
}

/// The quantity fields of `detail` that give an item's lifecycle totals, in Medusa's order.
const EXTRA: [(&str, &str); 6] = [
    ("fulfilled_quantity", "fulfilled_total"),
    ("shipped_quantity", "shipped_total"),
    ("return_requested_quantity", "return_requested_total"),
    ("return_received_quantity", "return_received_total"),
    ("return_dismissed_quantity", "return_dismissed_total"),
    ("written_off_quantity", "write_off_total"),
];

/// `getLineItemTotals` with the order's quantity fields, assigned onto the item.
fn item_totals(ctx: &mut Ctx, item: &mut Obj) -> Option<Vec<(&'static str, Dec)>> {
    let one = Dec::from(1);
    let inclusive = truthy(item.get("is_tax_inclusive"));
    let (rates, rate) = tax_rate(ctx, item)?;
    let quantity = ctx.num(item.get("quantity"))?;
    let unit_price = ctx.num(item.get("unit_price"))?;
    let total_price = unit_price.mul(&quantity);
    let subtotal = if inclusive {
        div(&total_price, &one.add(&rate))?
    } else {
        total_price
    };
    let adj = adjustments(ctx, item, &rate, Some(&quantity))?;
    let detail = item.get("detail").filter(|d| !d.is_null()).cloned();
    let detail = detail.as_ref();
    let detail_num = |ctx: &Ctx, key: &str| ctx.num(detail.and_then(|d| d.get(key)));
    let returned = detail_num(ctx, "return_received_quantity")?
        .add(&detail_num(ctx, "return_dismissed_quantity")?);
    let current = quantity.sub(&returned);
    let current_price = unit_price.mul(&current);
    let current_subtotal = if inclusive {
        div(&current_price, &one.add(&rate))?
    } else {
        current_price.clone()
    };
    let current_discounts = adj.subtotal_per_item.mul(&current);
    let taxable = current_subtotal.sub(&current_discounts);
    let tax = tax_total(ctx, item, &rates, &taxable, Some("total"))?;
    let original_tax = tax_total(ctx, item, &rates, &current_subtotal, Some("subtotal"))?;
    let full_taxable = subtotal.sub(&adj.subtotal);
    let full_tax = tax_total(ctx, item, &rates, &full_taxable, None)?;
    let full_net = full_taxable.add(&full_tax);
    let original_total = if inclusive {
        current_price
    } else {
        current_subtotal.add(&original_tax)
    };
    let mut totals: Vec<(&'static str, Dec)> = vec![
        ("subtotal", current_subtotal.clone()),
        ("total", taxable.add(&tax)),
        ("original_subtotal", original_total.sub(&original_tax)),
        ("original_total", original_total),
        ("discount_subtotal", current_discounts.clone()),
        ("discount_tax_total", original_tax.sub(&tax)),
        (
            "discount_total",
            current_discounts.add(&original_tax.sub(&tax)),
        ),
        ("tax_total", tax),
        ("original_tax_total", original_tax),
    ];
    // `Object.assign(item, totals)`: `quantity` and `unit_price` are the item's own big
    // numbers, assigned back in place.
    for (name, value) in &totals {
        let big = ctx.computed(value.clone())?;
        item.insert((*name).to_owned(), big);
    }
    let has = |key: &str| detail.is_some_and(|d| d.get(key).is_some());
    if has("return_requested_quantity")
        || has("return_received_quantity")
        || has("return_dismissed_quantity")
    {
        // `setRefundableTotal`.
        let all_returned = detail_num(ctx, "return_requested_quantity")?
            .add(&detail_num(ctx, "return_received_quantity")?)
            .add(&detail_num(ctx, "return_dismissed_quantity")?);
        let current = quantity.sub(&all_returned);
        let discount = if inclusive { &adj.total } else { &adj.subtotal };
        let per_unit = if current.is_zero() {
            ctx.computed(Dec::zero())?
        } else {
            Value::Null
        };
        if quantity.is_zero() {
            // `discount / 0` is NaN or infinite, and `0 * that` is NaN: the refundable total of
            // an item of quantity 0 with nothing returned is NaN. Other cases are not ported.
            if !current.is_zero() {
                return None;
            }
            item.insert("refundable_total_per_unit".into(), per_unit);
            let nan = ctx.nan();
            item.insert("refundable_total".into(), nan);
        } else {
            let discount_per_unit = div(discount, &quantity)?;
            let refundable_subtotal = current
                .mul(&unit_price)
                .sub(&current.mul(&discount_per_unit));
            let refundable_tax = if inclusive {
                Dec::zero()
            } else {
                tax_total(ctx, item, &rates, &refundable_subtotal, None)?
            };
            let refundable = refundable_subtotal.add(&refundable_tax);
            let per_unit = if current.is_zero() {
                per_unit
            } else {
                ctx.computed(div(&refundable, &current)?)?
            };
            item.insert("refundable_total_per_unit".into(), per_unit);
            let big = ctx.computed(refundable)?;
            item.insert("refundable_total".into(), big);
        }
    }
    let divisor = if quantity.is_zero() { one } else { quantity };
    let total_per_unit = div(&full_net, &divisor)?;
    for (field, total) in EXTRA {
        // `pickValueFromObject`: skipped only when undefined.
        let Some(target) = detail.and_then(|d| d.get(field)) else {
            continue;
        };
        let value = total_per_unit.mul(&ctx.num(Some(target))?);
        let big = ctx.computed(value.clone())?;
        item.insert(total.to_owned(), big);
        totals.push((total, value));
    }
    Some(totals)
}

/// `getShippingMethodTotals`, assigned onto the method.
fn shipping_totals(ctx: &mut Ctx, method: &mut Obj) -> Option<Vec<(&'static str, Dec)>> {
    let one = Dec::from(1);
    let inclusive = truthy(method.get("is_tax_inclusive"));
    let amount = ctx.num(method.get("amount"))?;
    let (rates, rate) = tax_rate(ctx, method)?;
    let subtotal = if inclusive {
        div(&amount, &one.add(&rate))?
    } else {
        amount.clone()
    };
    let adj = adjustments(ctx, method, &rate, None)?;
    let tax = tax_total(
        ctx,
        method,
        &rates,
        &subtotal.sub(&adj.subtotal),
        Some("total"),
    )?;
    let original_tax = tax_total(ctx, method, &rates, &subtotal, Some("subtotal"))?;
    let original_total = if inclusive {
        amount.clone()
    } else {
        subtotal.add(&original_tax)
    };
    let totals: Vec<(&'static str, Dec)> = vec![
        ("amount", amount),
        ("subtotal", subtotal.clone()),
        ("total", subtotal.sub(&adj.subtotal).add(&tax)),
        ("original_subtotal", original_total.sub(&original_tax)),
        ("original_total", original_total),
        ("discount_total", adj.total),
        ("discount_subtotal", adj.subtotal),
        ("discount_tax_total", adj.tax_total),
        ("tax_total", tax),
        ("original_tax_total", original_tax),
    ];
    for (name, value) in &totals {
        let big = ctx.computed(value.clone())?;
        method.insert((*name).to_owned(), big);
    }
    Some(totals)
}

fn get<'a>(totals: &'a [(&'static str, Dec)], name: &str) -> &'a Dec {
    &totals
        .iter()
        .find(|(n, _)| *n == name)
        .expect("a total computed above")
        .1
}

/// `decorateCartTotals` on the order.
fn decorate(ctx: &mut Ctx, order: &mut Obj, currency_digits: Option<u32>) -> Option<()> {
    // `includeTax` comes from `region.automatic_taxes`, which an order does not load.
    if order.contains_key("region") {
        return None;
    }
    let mut sum: Vec<(&'static str, Dec)> = Vec::new();
    let add = |sum: &mut Vec<(&'static str, Dec)>, name: &'static str, value: &Dec| match sum
        .iter_mut()
        .find(|(n, _)| *n == name)
    {
        Some((_, v)) => *v = v.add(value),
        None => sum.push((name, value.clone())),
    };
    let has_items = truthy(order.get("items"));
    let has_methods = truthy(order.get("shipping_methods"));
    let mut extra: Vec<(&'static str, Dec)> = Vec::new();
    let mut return_requested = Dec::zero();
    if has_items {
        let count = order["items"].as_array()?.len();
        let mut seen = std::collections::HashSet::new();
        for i in 0..count {
            let item = order.get_mut("items")?.get_mut(i)?.as_object_mut()?;
            // Totals are keyed by item id: a repeated id would share them.
            if let Some(id) = item.get("id").and_then(Value::as_str)
                && !seen.insert(id.to_owned())
            {
                return None;
            }
            let t = item_totals(ctx, item)?;
            let subtotal = get(&t, "subtotal");
            add(&mut sum, "subtotal", subtotal);
            add(&mut sum, "discount_total", get(&t, "discount_total"));
            add(&mut sum, "discount_subtotal", get(&t, "discount_subtotal"));
            add(
                &mut sum,
                "discount_tax_total",
                get(&t, "discount_tax_total"),
            );
            add(&mut sum, "item_total", get(&t, "total"));
            add(&mut sum, "original_item_total", get(&t, "original_total"));
            add(&mut sum, "original_item_subtotal", subtotal);
            add(&mut sum, "item_subtotal", subtotal);
            add(&mut sum, "item_tax_total", get(&t, "tax_total"));
            add(
                &mut sum,
                "original_item_tax_total",
                get(&t, "original_tax_total"),
            );
            add(&mut sum, "item_discount_total", get(&t, "discount_total"));
            for (_, total) in EXTRA {
                if let Some((_, v)) = t.iter().find(|(n, _)| *n == total) {
                    add(&mut extra, total, v);
                    if total == "return_requested_total" {
                        return_requested = return_requested.add(v);
                    }
                }
            }
        }
    }
    if has_methods {
        let count = order["shipping_methods"].as_array()?.len();
        for i in 0..count {
            let method = order
                .get_mut("shipping_methods")?
                .get_mut(i)?
                .as_object_mut()?;
            let t = shipping_totals(ctx, method)?;
            let subtotal = get(&t, "subtotal");
            add(&mut sum, "subtotal", subtotal);
            add(&mut sum, "discount_total", get(&t, "discount_total"));
            add(&mut sum, "discount_subtotal", get(&t, "discount_subtotal"));
            add(
                &mut sum,
                "discount_tax_total",
                get(&t, "discount_tax_total"),
            );
            add(&mut sum, "shipping_subtotal", subtotal);
            add(&mut sum, "shipping_total", get(&t, "total"));
            add(
                &mut sum,
                "original_shipping_total",
                get(&t, "original_total"),
            );
            add(&mut sum, "original_shipping_subtotal", subtotal);
            add(&mut sum, "shipping_tax_total", get(&t, "tax_total"));
            add(
                &mut sum,
                "original_shipping_tax_total",
                get(&t, "original_tax_total"),
            );
            add(
                &mut sum,
                "shipping_discount_total",
                get(&t, "discount_total"),
            );
        }
    }

    // `calculateCreditLinesTotal` with a tax rate of 0 (defined): each line gets its
    // `subtotal` and `total`; a sum within the currency's epsilon counts as 0.
    let mut credit = Dec::zero();
    let lines = match order.get("credit_lines") {
        Some(Value::Array(a)) => a.len(),
        Some(Value::Null) | None => 0,
        Some(_) => return None,
    };
    for i in 0..lines {
        let Some(amount) = order["credit_lines"][i].get("amount").cloned() else {
            continue;
        };
        let amount = ctx.num(Some(&amount))?;
        credit = credit.add(&amount);
        let sub = ctx.computed(amount.clone())?;
        let tot = ctx.computed(amount)?;
        let line = order.get_mut("credit_lines")?.get_mut(i)?.as_object_mut()?;
        line.insert("subtotal".into(), sub);
        line.insert("total".into(), tot);
    }
    let epsilon = currency_digits.map_or_else(|| Dec::unit(2), Dec::unit);
    if credit.abs().le(&epsilon) {
        credit = Dec::zero();
    }

    let of = |name: &str| {
        sum.iter()
            .find(|(n, _)| *n == name)
            .map_or_else(Dec::zero, |(_, v)| v.clone())
    };
    let tax = of("item_tax_total").add(&of("shipping_tax_total"));
    let total = of("subtotal")
        .add(&tax)
        .sub(&of("discount_subtotal"))
        .sub(&credit);
    let mut out: Vec<(&str, Dec)> = vec![
        ("total", total.clone()),
        ("subtotal", of("subtotal")),
        ("tax_total", tax),
        ("discount_total", of("discount_total")),
        ("discount_subtotal", of("discount_subtotal")),
        ("discount_tax_total", of("discount_tax_total")),
        ("credit_line_total", credit.clone()),
        ("credit_line_subtotal", credit),
        ("credit_line_tax_total", Dec::zero()),
        (
            "original_total",
            of("original_item_total").add(&of("original_shipping_total")),
        ),
        (
            "original_subtotal",
            of("original_item_subtotal").add(&of("original_shipping_subtotal")),
        ),
        (
            "original_tax_total",
            of("original_item_tax_total").add(&of("original_shipping_tax_total")),
        ),
    ];
    if has_items {
        for name in [
            "item_total",
            "item_subtotal",
            "item_tax_total",
            "item_discount_total",
            "original_item_total",
            "original_item_subtotal",
            "original_item_tax_total",
        ] {
            out.push((name, of(name)));
        }
        out.extend(extra);
    }
    if has_methods {
        for name in [
            "shipping_total",
            "shipping_subtotal",
            "shipping_tax_total",
            "shipping_discount_total",
            "original_shipping_tax_total",
            "original_shipping_subtotal",
            "original_shipping_total",
        ] {
            out.push((name, of(name)));
        }
    }
    for (name, value) in out {
        let big = ctx.computed(value)?;
        order.insert(name.to_owned(), big);
    }

    // The summary's `pending_difference`, worked out again from the total.
    if truthy(order.get("summary")) {
        let transaction = ctx.num(order["summary"].get("transaction_total"))?;
        let pending = total.sub(&return_requested).sub(&transaction);
        let value = if pending.abs().le(&epsilon) {
            Dec::zero()
        } else {
            pending
        };
        let big = ctx.computed(value)?;
        order
            .get_mut("summary")?
            .as_object_mut()?
            .insert("pending_difference".into(), big);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every order of `order-totals-golden.json`: what Medusa's own `formatOrder` returns,
    /// compared as text (keys in order, numbers as JavaScript prints them).
    #[test]
    fn orders_are_formatted_as_medusa_does() {
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("../order-totals-golden.json")).unwrap();
        assert!(cases.len() >= 14);
        for case in &cases {
            let name = case["name"].as_str().unwrap();
            let digits = case["currency_digits"].as_u64().map(|d| d as u32);
            let got = format_order(
                case["input"].as_object().unwrap().clone(),
                case["include_totals"].as_bool().unwrap(),
                digits,
            )
            .unwrap_or_else(|| panic!("{name}: declined"));
            let mut got = Value::Object(got);
            assert!(crate::store::js_numbers(&mut got), "{name}: numbers");
            let want = case["output"].to_string();
            let got = got.to_string();
            if got != want {
                let at = got
                    .bytes()
                    .zip(want.bytes())
                    .position(|(a, b)| a != b)
                    .unwrap_or(got.len().min(want.len()));
                let from = at.saturating_sub(200);
                panic!(
                    "{name}: differs at byte {at}\n got: {}\nwant: {}",
                    &got[from..(at + 200).min(got.len())],
                    &want[from..(at + 200).min(want.len())]
                );
            }
        }
    }

    #[test]
    fn trims_zeros_as_medusa() {
        assert_eq!(trim_zeros("10.000"), "10");
        assert_eq!(trim_zeros("10.500"), "10.5");
        assert_eq!(trim_zeros("7"), "7");
        assert_eq!(trim_zeros("1.50e-7"), "1.5e-7");
        assert_eq!(trim_zeros("1.000e+21"), "1e+21");
    }
}
