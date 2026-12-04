//! A cart's totals, as Medusa's `decorateCartTotals` computes them
//! (`@medusajs/utils/dist/totals`: `cart`, `line-item`, `shipping-method`, `tax`, `adjustment`,
//! `credit-lines`), with the same exact decimal arithmetic ([`crate::decimal`]). Tested against
//! `totals-golden.json`, which Medusa's own function produced
//! (`reference/src/scripts/dump-totals-golden.js`).
//!
//! The order of operations is Medusa's, on purpose: a division rounds at 20 places, so
//! `(a / q) * q` is not always `a`.

use crate::decimal::Dec;

/// A line item, or a shipping method (`quantity: None`).
pub struct Line {
    pub key: String,
    /// `unit_price`, or a shipping method's `amount`.
    pub price: Dec,
    pub quantity: Option<Dec>,
    pub tax_inclusive: bool,
    /// The `rate` of each tax line, in percent.
    pub rates: Vec<Dec>,
    /// Each adjustment's `amount` and whether it includes tax.
    pub adjustments: Vec<(Dec, bool)>,
}

pub struct Cart {
    pub items: Vec<Line>,
    pub shipping_methods: Vec<Line>,
    pub credit_lines: Vec<Dec>,
    /// The currency's decimal digits, when Medusa knows the currency.
    pub currency_digits: Option<u32>,
}

pub type Named = Vec<(&'static str, Dec)>;

pub struct Totals {
    pub cart: Named,
    /// Per line item and per shipping method, by key.
    pub items: Vec<(String, Named)>,
    pub shipping_methods: Vec<(String, Named)>,
}

struct Adjustments {
    total: Dec,
    subtotal: Dec,
    tax_total: Dec,
    subtotal_per_item: Dec,
}

/// `calculateAdjustmentTotal`.
fn adjustments(line: &Line, tax_rate: &Dec) -> Option<Adjustments> {
    let one = Dec::from(1);
    let (mut subtotal, mut total, mut tax_total) = (Dec::zero(), Dec::zero(), Dec::zero());
    for (amount, inclusive) in &line.adjustments {
        let adj_subtotal = if *inclusive {
            amount.div(&one.add(tax_rate))?
        } else {
            amount.clone()
        };
        let adj_tax = adj_subtotal.mul(tax_rate);
        total = total.add(&adj_subtotal.add(&adj_tax));
        subtotal = subtotal.add(&adj_subtotal);
        tax_total = tax_total.add(&adj_tax);
    }
    // `item?.quantity || 1`, then nothing per item when that is zero.
    let quantity = line.quantity.clone().unwrap_or(one);
    let subtotal_per_item = if quantity.is_zero() {
        Dec::zero()
    } else {
        subtotal.div(&quantity)?
    };
    Some(Adjustments {
        total,
        subtotal,
        tax_total,
        subtotal_per_item,
    })
}

/// `calculateTaxTotal`: each tax line's rate applied to the taxable amount.
fn tax_total(rates: &[Dec], taxable: &Dec) -> Option<Dec> {
    let hundred = Dec::from(100);
    let mut total = Dec::zero();
    for rate in rates {
        total = total.add(&taxable.mul(&rate.div(&hundred)?));
    }
    Some(total)
}

fn rate_sum(rates: &[Dec]) -> Option<Dec> {
    rates
        .iter()
        .fold(Dec::zero(), |sum, r| sum.add(r))
        .div(&Dec::from(100))
}

/// `getLineItemTotals`, for a cart (no returned quantities).
fn item_totals(item: &Line) -> Option<Named> {
    let quantity = item.quantity.clone()?;
    let tax_rate = rate_sum(&item.rates)?;
    let total_price = item.price.mul(&quantity);
    let subtotal = if item.tax_inclusive {
        total_price.div(&Dec::from(1).add(&tax_rate))?
    } else {
        total_price.clone()
    };
    let adj = adjustments(item, &tax_rate)?;
    let discounts_subtotal = adj.subtotal_per_item.mul(&quantity);
    let tax = tax_total(&item.rates, &subtotal.sub(&discounts_subtotal))?;
    let original_tax = tax_total(&item.rates, &subtotal)?;
    let original_total = if item.tax_inclusive {
        total_price
    } else {
        subtotal.add(&original_tax)
    };
    let discount_tax = original_tax.sub(&tax);
    Some(vec![
        ("subtotal", subtotal.clone()),
        ("total", subtotal.sub(&discounts_subtotal).add(&tax)),
        ("original_subtotal", original_total.sub(&original_tax)),
        ("original_total", original_total),
        ("discount_subtotal", discounts_subtotal.clone()),
        ("discount_tax_total", discount_tax.clone()),
        ("discount_total", discounts_subtotal.add(&discount_tax)),
        ("tax_total", tax),
        ("original_tax_total", original_tax),
    ])
}

/// `getShippingMethodTotals`.
fn shipping_totals(method: &Line) -> Option<Named> {
    let tax_rate = rate_sum(&method.rates)?;
    let subtotal = if method.tax_inclusive {
        method.price.div(&Dec::from(1).add(&tax_rate))?
    } else {
        method.price.clone()
    };
    let adj = adjustments(method, &tax_rate)?;
    let tax = tax_total(&method.rates, &subtotal.sub(&adj.subtotal))?;
    let original_tax = tax_total(&method.rates, &subtotal)?;
    let original_total = if method.tax_inclusive {
        method.price.clone()
    } else {
        subtotal.add(&original_tax)
    };
    Some(vec![
        ("amount", method.price.clone()),
        ("subtotal", subtotal.clone()),
        ("total", subtotal.sub(&adj.subtotal).add(&tax)),
        ("original_subtotal", original_total.sub(&original_tax)),
        ("original_total", original_total),
        ("discount_total", adj.total),
        ("discount_subtotal", adj.subtotal),
        ("discount_tax_total", adj.tax_total),
        ("tax_total", tax),
        ("original_tax_total", original_tax),
    ])
}

fn get<'a>(named: &'a Named, name: &str) -> &'a Dec {
    &named
        .iter()
        .find(|(n, _)| *n == name)
        .expect("a total computed above")
        .1
}

/// `decorateCartTotals`. `None` where bignumber.js would give a non-number (a division by zero).
pub fn cart_totals(cart: &Cart) -> Option<Totals> {
    let mut sum: std::collections::HashMap<&'static str, Dec> = std::collections::HashMap::new();
    let mut add = |name: &'static str, value: &Dec| {
        let entry = sum.entry(name).or_insert_with(Dec::zero);
        *entry = entry.add(value);
    };

    let mut items = Vec::with_capacity(cart.items.len());
    for item in &cart.items {
        let t = item_totals(item)?;
        let subtotal = get(&t, "subtotal");
        add("subtotal", subtotal);
        add("discount_total", get(&t, "discount_total"));
        add("discount_subtotal", get(&t, "discount_subtotal"));
        add("discount_tax_total", get(&t, "discount_tax_total"));
        add("item_total", get(&t, "total"));
        add("original_item_total", get(&t, "original_total"));
        add("original_item_subtotal", subtotal);
        add("item_subtotal", subtotal);
        add("item_tax_total", get(&t, "tax_total"));
        add("original_item_tax_total", get(&t, "original_tax_total"));
        add("item_discount_total", get(&t, "discount_total"));
        items.push((item.key.clone(), t));
    }
    let mut shipping_methods = Vec::with_capacity(cart.shipping_methods.len());
    for method in &cart.shipping_methods {
        let t = shipping_totals(method)?;
        let subtotal = get(&t, "subtotal");
        add("subtotal", subtotal);
        add("discount_total", get(&t, "discount_total"));
        add("discount_subtotal", get(&t, "discount_subtotal"));
        add("discount_tax_total", get(&t, "discount_tax_total"));
        add("shipping_subtotal", subtotal);
        add("shipping_total", get(&t, "total"));
        add("original_shipping_total", get(&t, "original_total"));
        add("original_shipping_subtotal", subtotal);
        add("shipping_tax_total", get(&t, "tax_total"));
        add("original_shipping_tax_total", get(&t, "original_tax_total"));
        add("shipping_discount_total", get(&t, "discount_total"));
        shipping_methods.push((method.key.clone(), t));
    }

    // `calculateCreditLinesTotal` with a tax rate of 0: nothing below the currency's smallest
    // unit counts.
    let credit: Dec = cart
        .credit_lines
        .iter()
        .fold(Dec::zero(), |sum, amount| sum.add(amount));
    let epsilon = cart.currency_digits.map_or_else(|| Dec::unit(2), Dec::unit);
    let dust = credit.abs().le(&epsilon);
    let (credit_total, credit_subtotal) = if dust {
        (Dec::zero(), Dec::zero())
    } else {
        (credit.clone(), credit)
    };

    let of = |name: &str| sum.get(name).cloned().unwrap_or_else(Dec::zero);
    let tax = of("item_tax_total").add(&of("shipping_tax_total"));
    let total = of("subtotal")
        .add(&tax)
        .sub(&of("discount_subtotal"))
        .sub(&credit_total);
    let cart_totals: Named = vec![
        ("total", total),
        ("subtotal", of("subtotal")),
        ("tax_total", tax),
        ("discount_total", of("discount_total")),
        ("discount_subtotal", of("discount_subtotal")),
        ("discount_tax_total", of("discount_tax_total")),
        ("credit_line_total", credit_total),
        ("credit_line_subtotal", credit_subtotal),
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
        ("item_total", of("item_total")),
        ("item_subtotal", of("item_subtotal")),
        ("item_tax_total", of("item_tax_total")),
        ("item_discount_total", of("item_discount_total")),
        ("original_item_total", of("original_item_total")),
        ("original_item_subtotal", of("original_item_subtotal")),
        ("original_item_tax_total", of("original_item_tax_total")),
        ("shipping_total", of("shipping_total")),
        ("shipping_subtotal", of("shipping_subtotal")),
        ("shipping_tax_total", of("shipping_tax_total")),
        ("shipping_discount_total", of("shipping_discount_total")),
        (
            "original_shipping_tax_total",
            of("original_shipping_tax_total"),
        ),
        (
            "original_shipping_subtotal",
            of("original_shipping_subtotal"),
        ),
        ("original_shipping_total", of("original_shipping_total")),
    ];
    Some(Totals {
        cart: cart_totals,
        items,
        shipping_methods,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn dec(v: &Value) -> Dec {
        match v {
            Value::String(s) => Dec::parse(s).unwrap(),
            other => Dec::parse(&other.to_string()).unwrap(),
        }
    }

    fn line(v: &Value, price: &str, with_quantity: bool) -> Line {
        Line {
            key: v["id"].as_str().unwrap().to_owned(),
            price: dec(&v[price]),
            quantity: with_quantity.then(|| dec(&v["quantity"])),
            tax_inclusive: v["is_tax_inclusive"].as_bool().unwrap(),
            rates: v["tax_lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| dec(&t["rate"]))
                .collect(),
            adjustments: v["adjustments"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| {
                    (
                        dec(&a["amount"]),
                        a["is_tax_inclusive"].as_bool().unwrap_or(false),
                    )
                })
                .collect(),
        }
    }

    fn check(case: &str, what: &str, got: &Named, expect: &Value) {
        let expect = expect.as_object().unwrap();
        assert_eq!(got.len(), expect.len(), "{case} {what}: number of totals");
        for (name, value) in got {
            let want = expect
                .get(*name)
                .unwrap_or_else(|| panic!("{case} {what}: no {name}"));
            assert_eq!(
                value.to_json().unwrap().as_f64(),
                want.as_f64(),
                "{case} {what}.{name}"
            );
        }
    }

    /// Every cart of `totals-golden.json`: what Medusa's own `decorateCartTotals` computes.
    #[test]
    fn totals_are_medusas() {
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("../totals-golden.json")).unwrap();
        assert!(cases.len() >= 14);
        for case in &cases {
            let name = case["name"].as_str().unwrap();
            let input = &case["input"];
            let digits = match input["currency_code"].as_str() {
                Some("jpy") => Some(0),
                _ => Some(2),
            };
            let cart = Cart {
                items: input["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| line(i, "unit_price", true))
                    .collect(),
                shipping_methods: input["shipping_methods"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| line(s, "amount", false))
                    .collect(),
                credit_lines: input["credit_lines"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|c| dec(&c["amount"]))
                    .collect(),
                currency_digits: digits,
            };
            let totals = cart_totals(&cart).unwrap();
            check(name, "cart", &totals.cart, &case["expect"]["cart"]);
            for ((_, got), want) in totals
                .items
                .iter()
                .zip(case["expect"]["items"].as_array().unwrap())
            {
                check(name, "item", got, want);
            }
            for ((_, got), want) in totals
                .shipping_methods
                .iter()
                .zip(case["expect"]["shipping_methods"].as_array().unwrap())
            {
                check(name, "shipping method", got, want);
            }
        }
    }
}
