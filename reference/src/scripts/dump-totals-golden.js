// Writes what Medusa's own decorateCartTotals computes for a set of carts (to GOLDEN_OUT): taxes,
// tax-inclusive prices, discounts, shipping, credit lines. rustdusa's port of the totals is
// tested against this file.
//
//   GOLDEN_OUT=../rust/app/totals-golden.json node src/scripts/dump-totals-golden.js
const fs = require("node:fs")
const path = require("node:path")

const scope = path.dirname(path.dirname(require.resolve("@medusajs/medusa/package.json")))
const { decorateCartTotals } = require(path.join(scope, "utils/dist/totals/cart/index.js"))

const item = (id, unit_price, quantity, extra = {}) => ({
  id, unit_price, quantity, is_tax_inclusive: false, tax_lines: [], adjustments: [], ...extra,
})
const ship = (id, amount, extra = {}) => ({ id, amount, is_tax_inclusive: false, tax_lines: [], adjustments: [], ...extra })
const tax = (...rates) => rates.map((rate) => ({ rate }))

const carts = {
  empty: { items: [], shipping_methods: [], credit_lines: [] },
  plain: { items: [item("a", "10", 1), item("b", "2.75", 3)], shipping_methods: [ship("s", "10")], credit_lines: [] },
  tax_exclusive: { items: [item("a", "19.99", 2, { tax_lines: tax(19) })], shipping_methods: [ship("s", "4.9", { tax_lines: tax(19) })], credit_lines: [] },
  tax_inclusive: {
    items: [item("a", "19.99", 2, { is_tax_inclusive: true, tax_lines: tax(19) }), item("b", "100", 1, { is_tax_inclusive: true, tax_lines: tax(7, 2.5) })],
    shipping_methods: [ship("s", "5.95", { is_tax_inclusive: true, tax_lines: tax(19) })],
    credit_lines: [],
  },
  two_rates: { items: [item("a", "33.33", 3, { tax_lines: tax(7, 2.5) })], shipping_methods: [], credit_lines: [] },
  discount: {
    items: [item("a", "10", 3, { tax_lines: tax(25), adjustments: [{ amount: "10", is_tax_inclusive: false }] })],
    shipping_methods: [ship("s", "8", { tax_lines: tax(25), adjustments: [{ amount: "3" }] })],
    credit_lines: [],
  },
  discount_inclusive: {
    items: [
      item("a", "59.5", 2, { is_tax_inclusive: true, tax_lines: tax(19), adjustments: [{ amount: "11.9", is_tax_inclusive: true }, { amount: "1", is_tax_inclusive: false }] }),
      item("b", "7", 7, { tax_lines: tax(19), adjustments: [{ amount: "1", is_tax_inclusive: true }] }),
    ],
    shipping_methods: [],
    credit_lines: [],
  },
  thirds: { items: [item("a", "0.1", 3, { adjustments: [{ amount: "0.2", is_tax_inclusive: false }] }), item("b", "1", 3, { tax_lines: tax(33.333) })], shipping_methods: [], credit_lines: [] },
  zero_quantity: { items: [item("a", "5", 0, { tax_lines: tax(10), adjustments: [{ amount: "1", is_tax_inclusive: false }] })], shipping_methods: [], credit_lines: [] },
  credit: { items: [item("a", "50", 1)], shipping_methods: [], credit_lines: [{ amount: "12.5" }, { amount: "0.25" }] },
  credit_dust: { items: [item("a", "50", 1)], shipping_methods: [], credit_lines: [{ amount: "0.004" }] },
  credit_dust_jpy: { currency_code: "jpy", items: [item("a", "500", 1)], shipping_methods: [], credit_lines: [{ amount: "0.4" }] },
  tiny: { items: [item("a", "0.00004", 2), item("b", "0.00006", 1)], shipping_methods: [], credit_lines: [] },
  large: { items: [item("a", "123456789.123456789", 987, { tax_lines: tax(17.5) })], shipping_methods: [ship("s", "0.01")], credit_lines: [] },
}

const ITEM = ["subtotal", "total", "original_subtotal", "original_total", "discount_subtotal", "discount_tax_total", "discount_total", "tax_total", "original_tax_total"]
const SHIP = ["amount", ...ITEM]
const pick = (o, keys) => Object.fromEntries(keys.filter((k) => k in o).map((k) => [k, o[k]]))
const cases = Object.entries(carts).map(([name, input]) => {
  const cart = decorateCartTotals(JSON.parse(JSON.stringify({ currency_code: "eur", ...input })))
  const { items, shipping_methods, credit_lines, currency_code, ...totals } = cart
  return JSON.parse(JSON.stringify({
    name,
    input: { currency_code: "eur", ...input },
    expect: { cart: totals, items: items.map((i) => pick(i, ITEM)), shipping_methods: shipping_methods.map((s) => pick(s, SHIP)) },
  }))
})
fs.writeFileSync(process.env.GOLDEN_OUT, JSON.stringify(cases, null, 1) + "\n")
console.log(`${cases.length} carts -> ${process.env.GOLDEN_OUT}`)
