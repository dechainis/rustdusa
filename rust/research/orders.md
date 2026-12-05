# Orders with their totals

How Medusa 2.23.1 answers an order with totals and relations, in the Store API (detail, list, the
answer of a cart completion) and the Admin API (list, detail, preview, changes), and what
rustdusa ports. Ported in `rust/app/src/order_totals.rs`, `store/orders.rs`, `admin/orders.rs`;
checked by `order-totals-golden.json` (Medusa's own `formatOrder` on 14 orders, compared as text),
the recorded cases `zzzzzz-orders` and `scenarios/orders.json`, and on a lab Medusa over a copy of
the fixture (21 requests, byte for byte, dates included).

Sources (under `node_modules/@medusajs/`):
- `order/dist/utils/transform-order.js` (`formatOrder`), `order/dist/utils/base-repository-find.js`
  (the versioned `find`: `populateWhere` on `version`, `orderBy: { id: "ASC" }`, the adjustments of
  the item's version), `order/dist/services/order-module-service.js` (`shouldIncludeTotals`,
  `addRelationsToCalculateTotals`, `retrieveOrder`, `listOrders`, `previewOrderChange`,
  `getActiveOrderChange_`)
- `utils/dist/totals/cart/index.js` (`decorateCartTotals`), `line-item/index.js`
  (`getLineItemTotals`, `setRefundableTotal`), `shipping-method`, `tax`, `adjustment`,
  `credit-lines`, `big-number.js`, `math.js`, `transform-properties-to-bignumber.js`,
  `create-raw-properties-from-bignumber.js`, `common/trim-zeros.js`
- `core-flows/dist/order/workflows/get-order-detail.js`, `get-orders-list.js`,
  `order/utils/aggregate-status.js`
- `medusa/dist/api/store/orders/*`, `medusa/dist/api/admin/orders/*` (`route.js`,
  `[id]/route.js`, `[id]/preview/route.js`, `[id]/changes/route.js`, `query-config.js`,
  `validators.js`, `middlewares.js`), `store/carts/[id]/complete/route.js`

## The totals: `formatOrder`

There is no `decorateOrderTotals` in 2.23: `formatOrder(order, { includeTotals })` runs the
cart's `decorateCartTotals` on the order, then `createRawPropertiesFromBigNumber`. Facts:

- The module's repository returns `items` as `order_item` rows (the version's quantities) with
  the line item under `item`; `formatOrder` writes each item as `{ ...line item, quantity,
  raw_quantity, unit_price: detail.unit_price ?? item.unit_price, raw_unit_price, compare_at_*,
  metadata: detail.metadata ?? item.metadata, line_item_metadata: item.metadata, detail }`, the
  order item without `order` and `item` as `detail`. Shipping methods: the method with `order_id`
  and the `order_shipping` row (without `shipping_method`, `order`, `return`, `claim`,
  `exchange`) as `detail`. `summary` becomes `summary[0].totals`.
- `transformPropertiesToBigNumber` turns every non-null `raw_x` (at any depth: items, details,
  tax lines, the summary) into a big number at `x`, in place or appended. Totals are assigned
  with `Object.assign` (known keys keep their place, new ones are appended), and
  `createRawPropertiesFromBigNumber` writes `raw_x` beside every big number, its value through
  `trimZeros`. `JSON.stringify` writes a big number as `toNumber()`, 0 within 0.0001.
- An item's totals use its *current* quantity, `quantity - return_received - return_dismissed`;
  `refundable_total` and `refundable_total_per_unit` (whenever `detail` has a return quantity
  key, i.e. always) also take `return_requested` out, and a tax-inclusive item's refundable total
  has no tax added. Then `fulfilled_total`, `shipped_total`, `return_requested_total`,
  `return_received_total`, `return_dismissed_total`, `write_off_total` = the full-quantity net
  total per unit × that quantity, summed on the order too.
- Each tax line gets `total` (on the discounted amount) and `subtotal`; each adjustment its own
  `subtotal` and `total`; each credit line `subtotal` and `total` (tax rate 0).
- The order gets the cart's totals plus `item_discount_total`, the six lifecycle totals and
  `shipping_discount_total`; the summary's `pending_difference` is worked out again as
  `total - sum(return_requested_total) - transaction_total`, 0 within the currency's epsilon
  (`1 / 10^digits`, 0.01 for an unknown currency).

Quirk ported: an item of quantity 0 divides its discount by 0, so its `refundable_total` is
`NaN`: written `null`, with `raw_refundable_total: { value: "NaN" }` (golden case `thirds`).

## Reading an order

- Totals are computed only when the module's select names one of its total fields
  (`shouldIncludeTotals`). `item_discount_total`, `shipping_discount_total` and the lifecycle
  totals are set by `decorateCartTotals` but are not in that list: alone they are left out;
  `gift_card_total` and `gift_card_tax_total` are allowed fields nothing sets.
- With totals the module loads the order's version of items (with tax lines and adjustments),
  shipping methods and credit lines whatever the fields say; the query layer then keeps only the
  fields asked for. The order's keys follow the field list; `*` levels keep the module's order:
  the item and shipping method keys above, then the variant read from the product module
  (`*items.variant`, `*items.variant.product`), appended by the query after the module answers.
- Items come in `order_item` id order in every answer seen; Medusa's joined query has no ORDER BY
  on them, so rustdusa reads them only when their physical order is their id order.
- `getOrderDetailWorkflow` adds `id`, `status`, `version`, `payment_collections.*`,
  `fulfillments.*` after the request's fields (deduplicated, first place kept), then sets the two
  statuses. The store route filters `is_draft_order: false`; the admin route does not, and
  passes `version` from the query.
- `getOrdersListWorkflow` adds `id`, `status`, `version`, `items.*` and some payment collection
  and fulfillment fields, then deletes `payment_collections`, `fulfillments` and `items` from each
  row unless a requested field mentions them; statuses last. Rows by id; store `limit` 50 (only
  the customer's orders), admin `limit` 15 (the validator's default, not the query config's 20).
- `POST /store/carts/:id/complete` reads the order with a plain `query.graph`: no extras.
- `GET /admin/orders/:id/preview` is `previewOrderChange`: `retrieveOrder` with `id`, `version`,
  `items.detail`, `summary`, `total`, `email` and the relations `transactions`, `credit_lines`;
  with no active change it returns that order as is (no query field filter: `fields` is parsed
  and ignored), keys `id, version, email, summary, items, shipping_methods, transactions,
  credit_lines`, then every order total and its raw twin.
- `GET /admin/orders/:id/changes` is a `remoteQuery` of `order_change` by `order_id`.
- A payment in full (`*payment_collections.payments`, admin) carries `payment_session_id` after
  its `deleted_at`, where the generic reader would write it at its definition: moved in
  `orders.rs` (the order item's `item_id`, also a key not stored itself, sits at the same place).

## What rustdusa answers, what it leaves to Medusa

Answered, for the fields of `Shape`: the order's columns, `summary`, totals and statuses, plus,
with totals, either no relation or exactly the route's default relations:
- `GET /store/orders/:id` (anonymous, only `fields`), `GET /store/orders` (a customer's bearer
  token, `fields`, `limit`, `offset`; no relation), `POST /store/carts/:id/complete`'s answer
  (an order created in Rust, or the second run on a completed cart);
- `GET /admin/orders` (`fields`, `limit`, `offset`), `GET /admin/orders/:id` (only `fields`),
  `GET /admin/orders/:id/preview` (no query or `fields`), `GET /admin/orders/:id/changes` (no
  query) when the order has no change.

On orders with no fulfillment, at most one payment collection with nothing captured or refunded,
one summary row for the version, and, when totals or relations are read, no tax line,
adjustment, credit line or transaction, both addresses, live variants, items and shipping
methods stored in id order.

Left to Medusa: filters, `q`, `order`, the admin `version`, relations other than the defaults
(`*items` alone, list rows with items or payment collections), tax lines, adjustments, credit
lines, transactions, fulfillments, several payment collections, captured or refunded amounts,
order changes (preview and changes), unknown orders (404), any other credential.

**Not verified:** tax lines and adjustments on an order (the totals module computes them, golden
cases `taxes` and `discounts`, but the rows' own keys as the module serializes them were not
compared); the order of items whose physical order differs from their id order.
