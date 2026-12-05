// Writes what the order module's own formatOrder (with decorateCartTotals and
// createRawPropertiesFromBigNumber) makes of a set of orders, read the way the module's repository
// returns them (order_item rows with their line item under `item`, order_shipping rows with their
// method under `shipping_method`, the summary as a list). rustdusa's port (rust/app/src/order_totals.rs)
// is tested against this file, key order included.
//
//   GOLDEN_OUT=../rust/app/order-totals-golden.json node src/scripts/dump-order-totals-golden.js
const fs = require("node:fs")

const { formatOrder } = require("@medusajs/order/dist/utils/transform-order.js")
const { Order } = require("@medusajs/order/dist/models")

const T = "2026-01-01T00:00:00.000Z"
const raw = (v) => (v == null ? null : { value: String(v), precision: 20 })
const num = (v) => (v == null ? null : Number(v))

const taxLine = (id, rate) => ({
  id, description: "VAT", tax_rate_id: null, code: "vat", rate: num(rate), provider_id: null,
  metadata: null, raw_rate: raw(rate), created_at: T, updated_at: T, deleted_at: null,
})
const adjustment = (id, amount, is_tax_inclusive = false) => ({
  id, version: 1, description: null, promotion_id: null, code: "PROMO", amount: num(amount),
  provider_id: null, is_tax_inclusive, raw_amount: raw(amount), created_at: T, updated_at: T, deleted_at: null,
})
const lineItem = (id, unit_price, extra = {}) => ({
  id, title: "Item " + id, subtitle: null, thumbnail: null, variant_id: null, product_id: null,
  product_title: null, product_description: null, product_subtitle: null, product_type: null,
  product_type_id: null, product_collection: null, product_handle: null, variant_sku: null,
  variant_barcode: null, variant_title: null, variant_option_values: null, requires_shipping: true,
  is_giftcard: false, is_discountable: true, is_tax_inclusive: extra.is_tax_inclusive ?? false,
  is_custom_price: false, metadata: extra.metadata ?? {},
  raw_compare_at_unit_price: raw(extra.compare_at_unit_price), raw_unit_price: raw(unit_price),
  created_at: T, updated_at: T, deleted_at: null,
  tax_lines: extra.tax_lines ?? [], adjustments: extra.adjustments ?? [],
  compare_at_unit_price: num(extra.compare_at_unit_price), unit_price: num(unit_price),
})
const QUANTITIES = ["fulfilled", "delivered", "shipped", "return_requested", "return_received", "return_dismissed", "written_off"]
const orderItem = (id, item, quantity, q = {}) => {
  const detail = {
    id, version: 1, metadata: q.metadata === undefined ? {} : q.metadata, order_id: "order_1",
    raw_unit_price: raw(q.unit_price), raw_compare_at_unit_price: raw(q.compare_at_unit_price),
    raw_quantity: raw(quantity),
  }
  for (const k of QUANTITIES) detail[`raw_${k}_quantity`] = raw(q[k] ?? 0)
  Object.assign(detail, { created_at: T, updated_at: T, deleted_at: null, item_id: item.id, item })
  Object.assign(detail, {
    unit_price: num(q.unit_price), compare_at_unit_price: num(q.compare_at_unit_price), quantity: num(quantity),
  })
  for (const k of QUANTITIES) detail[`${k}_quantity`] = num(q[k] ?? 0)
  return detail
}
const shippingMethod = (id, amount, extra = {}) => ({
  id, name: "Shipping " + id, description: null, is_tax_inclusive: extra.is_tax_inclusive ?? false,
  is_custom_amount: false, shipping_option_id: "so_1", data: {}, metadata: null, raw_amount: raw(amount),
  created_at: T, updated_at: T, deleted_at: null, tax_lines: extra.tax_lines ?? [],
  adjustments: extra.adjustments ?? [], amount: num(amount),
})
const orderShipping = (id, method) => ({
  id, version: 1, order_id: "order_1", return_id: null, exchange_id: null, claim_id: null,
  shipping_method: method, created_at: T, updated_at: T, deleted_at: null, shipping_method_id: method.id,
})
const summary = (total, transaction = 0) => {
  const t = {
    paid_total: transaction, raw_paid_total: raw(transaction), refunded_total: 0,
    accounting_total: total, credit_line_total: 0, transaction_total: transaction,
    pending_difference: total - transaction, raw_refunded_total: raw(0), current_order_total: total,
    original_order_total: total, raw_accounting_total: raw(total), raw_credit_line_total: raw(0),
    raw_transaction_total: raw(transaction), raw_pending_difference: raw(total - transaction),
    raw_current_order_total: raw(total), raw_original_order_total: raw(total),
  }
  return [{ totals: t }]
}
const creditLine = (id, amount) => ({
  id, version: 1, reference: "refund", reference_id: null, amount: num(amount), raw_amount: raw(amount),
  metadata: null, order_id: "order_1", created_at: T, updated_at: T, deleted_at: null,
})
const order = (extra) => ({
  id: "order_1", status: "pending", currency_code: "eur", version: 1, email: "a@example.com",
  created_at: T, updated_at: T, credit_lines: [], items: [], shipping_methods: [], ...extra,
})

const orders = {
  plain: order({
    summary: summary(50),
    items: [orderItem("oi_a", lineItem("li_a", 10), 1), orderItem("oi_b", lineItem("li_b", 10), 3)],
    shipping_methods: [orderShipping("os_1", shippingMethod("sm_1", 10))],
  }),
  taxes: order({
    summary: summary(59.5),
    items: [
      orderItem("oi_a", lineItem("li_a", 19.99, { tax_lines: [taxLine("tl_a", 19)] }), 2),
      orderItem("oi_b", lineItem("li_b", 100, { is_tax_inclusive: true, tax_lines: [taxLine("tl_b", 7), taxLine("tl_c", 2.5)] }), 1),
    ],
    shipping_methods: [orderShipping("os_1", shippingMethod("sm_1", 4.9, { tax_lines: [taxLine("tl_s", 19)] }))],
  }),
  discounts: order({
    summary: summary(30),
    items: [
      orderItem("oi_a", lineItem("li_a", 10, { tax_lines: [taxLine("tl_a", 25)], adjustments: [adjustment("ad_a", 10)] }), 3),
      orderItem("oi_b", lineItem("li_b", 59.5, {
        is_tax_inclusive: true, tax_lines: [taxLine("tl_b", 19)],
        adjustments: [adjustment("ad_b", 11.9, true), adjustment("ad_c", 1)],
      }), 2),
    ],
    shipping_methods: [orderShipping("os_1", shippingMethod("sm_1", 8, { tax_lines: [taxLine("tl_s", 25)], adjustments: [adjustment("ad_s", 3)] }))],
  }),
  returns: order({
    summary: summary(70, 20),
    items: [
      orderItem("oi_a", lineItem("li_a", 10, { tax_lines: [taxLine("tl_a", 10)] }), 5, {
        fulfilled: 4, shipped: 4, delivered: 3, return_requested: 1, return_received: 1, return_dismissed: 1, written_off: 1,
      }),
      orderItem("oi_b", lineItem("li_b", 12, { is_tax_inclusive: true, tax_lines: [taxLine("tl_b", 20)], adjustments: [adjustment("ad_b", 6, true)] }), 3, {
        return_requested: 2,
      }),
    ],
  }),
  detail_prices: order({
    summary: summary(14),
    items: [
      orderItem("oi_a", lineItem("li_a", 10, { compare_at_unit_price: 15, metadata: { gift: true } }), 1, { unit_price: 7, compare_at_unit_price: 9, metadata: null }),
      orderItem("oi_b", lineItem("li_b", 3.5, { compare_at_unit_price: 4 }), 2, { metadata: { note: "x" } }),
    ],
  }),
  thirds: order({
    summary: summary(3.3),
    items: [
      orderItem("oi_a", lineItem("li_a", 0.1, { adjustments: [adjustment("ad_a", 0.2)] }), 3),
      orderItem("oi_b", lineItem("li_b", 1, { tax_lines: [taxLine("tl_b", 33.333)] }), 3, { return_received: 1 }),
      orderItem("oi_c", lineItem("li_c", 5, { tax_lines: [taxLine("tl_c", 10)], adjustments: [adjustment("ad_c", 1)] }), 0),
    ],
  }),
  credit_lines: order({
    summary: summary(37.25),
    items: [orderItem("oi_a", lineItem("li_a", 50), 1)],
    credit_lines: [creditLine("cl_1", 12.5), creditLine("cl_2", 0.25)],
  }),
  credit_dust_jpy: order({
    currency_code: "jpy",
    summary: summary(500),
    items: [orderItem("oi_a", lineItem("li_a", 500), 1)],
    credit_lines: [creditLine("cl_1", 0.4)],
  }),
  pending_dust: order({
    summary: summary(10, 9.995),
    items: [orderItem("oi_a", lineItem("li_a", 10), 1)],
  }),
  unknown_currency: order({
    currency_code: "xyz",
    summary: summary(10, 9.995),
    items: [orderItem("oi_a", lineItem("li_a", 10), 1)],
  }),
  no_summary: order({
    items: [orderItem("oi_a", lineItem("li_a", 2.75), 4)],
    shipping_methods: [orderShipping("os_1", shippingMethod("sm_1", 0)), orderShipping("os_2", shippingMethod("sm_2", 5.95, { is_tax_inclusive: true, tax_lines: [taxLine("tl_s", 19)] }))],
  }),
  large: order({
    summary: summary(1),
    items: [orderItem("oi_a", lineItem("li_a", "123456789.123456789", { tax_lines: [taxLine("tl_a", 17.5)] }), 987)],
    shipping_methods: [orderShipping("os_1", shippingMethod("sm_1", 0.01))],
  }),
}

const DIGITS = { eur: 2, jpy: 0 }
const cases = []
for (const [name, input] of Object.entries(orders)) {
  for (const includeTotals of name === "plain" || name === "returns" ? [true, false] : [true]) {
    const copy = JSON.parse(JSON.stringify(input))
    const output = formatOrder(copy, { entity: Order, includeTotals })
    cases.push(JSON.parse(JSON.stringify({
      name: includeTotals ? name : `${name}_without_totals`,
      include_totals: includeTotals,
      currency_digits: DIGITS[input.currency_code] ?? null,
      input,
      output,
    })))
  }
}
fs.writeFileSync(process.env.GOLDEN_OUT, JSON.stringify(cases, null, 1) + "\n")
console.log(`${cases.length} orders -> ${process.env.GOLDEN_OUT}`)
