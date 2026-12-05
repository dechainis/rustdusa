# Completing a cart, reading the order

How Medusa 2.23.1 completes a cart with its system payment provider and answers the order, and
what rustdusa ports. Ported in `rust/app/src/store/cart_complete.rs` and `store/orders.rs`;
checked by `scenarios/checkout.json` (every row and event of two orders created in Rust) and the
recorded cases `zzzzz-complete`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/store/carts/[id]/complete/route.js`, `carts/middlewares.js` (the route takes
  `StoreGetOrderParams` with the orders' `retrieveTransformQueryConfig`)
- `medusa/dist/api/store/orders/route.js`, `[id]/route.js`, `query-config.js`
- `core-flows/dist/cart/workflows/complete-cart.js`; `cart/utils/fields.js` (`completeCartFields`),
  `cart/utils/prepare-line-item-data.js`, `cart/utils/prepare-confirm-inventory-input.js`;
  steps `validate-cart-items.js`, `validate-cart-payments.js`, `validate-shipping.js`,
  `validate-cart-tax-country.js`, `compensate-payment-if-needed.js`, `reserve-inventory.js`,
  `update-carts.js`
- `core-flows/dist/order/steps/create-orders.js`, `add-order-transaction.js`;
  `order/workflows/get-order-detail.js`, `get-orders-list.js`; `order/utils/aggregate-status.js`
- `core-flows/dist/payment/steps/authorize-payment-session.js`,
  `payment-collection/utils/region-payment-providers.js`, `common/steps/emit-event.js`,
  `promotion/steps/register-usage.js`
- `order/dist/services/order-module-service.js` (`createOrders`, `createOrders_`,
  `createOrderAddresses_`, `createOrderLineItemsBulk_`, `shouldIncludeTotals`),
  `order/dist/utils/calculate-order-change.js`, `utils/transform-order.js` (`formatOrder`)
- `inventory/dist/services/inventory-module.js` (`createReservationItems_`, `ensureInventoryLevels`)
- `payment/dist/services/payment-module.js` (`authorizePaymentSession`, `authorizePaymentSession_`,
  `maybeUpdatePaymentCollection_`), `providers/system.js`
- `event-bus-redis/dist/services/event-bus-redis.js` (`buildEvents`), `utils/dist/event-bus`
  (`EventPriority`)
- A plain Medusa run on the scenario (rows and the event log), and a lab Medusa on a copy of its
  database answering the order with 20 field shapes.

## `completeCartWorkflow`

In order (the workflow is `store: true`: each run writes a `workflow_execution` row, Medusa's
bookkeeping, compared by neither check):

1. `acquireLockStep` on the cart id (the locking module; in-memory in the plain Medusa).
2. In parallel: the `order_cart` link of the cart (`orderId`), and the cart with
   `completeCartFields` (every total, items with tax lines, adjustments and the variant's
   inventory down to stock locations and their sales channels, shipping methods, addresses,
   region with countries, credit lines, `payment_collection.*` with its sessions, promotions).
3. `validateCartItemsStep`: no item → 400 `Cannot complete a cart with no items`.
4. `validateCartPaymentsStep`: `credit_line_total >= 0` and `total <= 0` → no payment needed
   (empty list, and then no authorization at all). Otherwise: no collection → 400
   `Payment collection has not been initiated for cart`; no session in `pending`,
   `requires_more`, `authorized`, `captured` or `pending_authorization` → 400
   `Payment sessions are required to complete cart`; a session whose provider is not linked to
   the region (`region.payment_providers.id`, through `region_payment_provider`) → 400. Amounts
   are never compared with the cart's total.
5. `compensatePaymentIfNeededStep` (only a compensation: refunds a captured payment if the
   workflow fails later), the `validate` hook.
6. **When `orderId` exists, everything below is skipped**: the workflow returns that order's id.
   So completing a completed cart validates again (items, payments) and answers its order,
   writing nothing. The route then reads it.
7. `shipping-options-query` (`id`, `shipping_profile_id` of the methods' options) and
   `validateShippingStep`: items that require shipping and no method → 400 `No shipping method
   selected but the cart contains items that require shipping.`; an item whose product's shipping
   profile no method's option has → 400.
8. `validateCartTaxCountryStep`: automatic taxes, a region with countries, something taxable and
   a shipping address without `country_code` → 400.
9. `createOrdersStep([cartToOrder])` → `orderModule.createOrders`:
   - `createOrderAddresses_`: the billing address, then the shipping one, each `{ ...cart address }`
     without its id, so **the order address keeps the cart address's `created_at` and
     `updated_at`** (and `customer_id`, `metadata`).
   - The order: `region_id`, `customer_id` (`cart.customer?.id`), `sales_channel_id`, `status`
     `pending`, `email`, `currency_code` (lower case), `locale`, `metadata` (the cart's),
     `no_notification` false, the address ids, `display_id` from the `order_display_id_seq`
     default, `version` 1, `custom_display_id` from `generateCustomDisplayId_` (null by default).
   - Its summary (`order_summary`, version 1): `calculateOrderChange` with no action and no
     transaction on `decorateCartTotals` of the order input: `original_order_total`,
     `current_order_total`, `pending_difference` and `accounting_total` are the total;
     `transaction_total`, `paid_total`, `refunded_total`, `credit_line_total` 0; each with its
     `raw_` twin `{ value, precision: 20 }`. The total went through `JSON.stringify` (a number).
   - Its shipping methods (`order_shipping_method`, then the version row `order_shipping`):
     `name`, `description`, `amount` from the cart method's `raw_amount`, `is_tax_inclusive`,
     `shipping_option_id`, `data`, `metadata`, `is_custom_amount` false.
   - `createOrderLineItemsBulk_`: the line items (`order_line_item`), then their version rows
     (`order_item`: version 1, the quantity with its raw twin, every other quantity 0, the item's
     metadata, `unit_price` null). `prepareLineItemData` takes each field from the cart item
     (`item.x ?? variant...`, and the variant is only loaded with ids and inventory, so in
     practice the item's value), except `product_id` and `variant_id` (the variant's),
     `is_giftcard` (the product's), `metadata` (`item.metadata ?? {}`), `product_type_id` and
     `product_collection` (`?? null`), `is_custom_price` (only written when true).
   - Tax lines, adjustments and credit lines of the order when the cart has them (not ported).
10. In parallel: `createRemoteLinkStep` (`order_cart`, `order_promotion` per promotion,
    `order_payment_collection`; dates are the link tables' defaults), `updateCartsStep`
    (`completed_at` = now, `cart.cart.updated`), `reserveInventoryStep`, `registerUsageStep`
    (nothing without adjustments), `emitEventStep` `order.placed` `{ id }` with
    `priority: EventPriority.CRITICAL` (10).
11. `reserveInventoryStep` (input from `prepareConfirmInventoryInput`): for each order item whose
    variant manages inventory and for each of its inventory items, a `reservation_item`
    (`line_item_id` is the **order** line item, `quantity` = required × item quantity, the first
    location of `location_ids`: the sales channel's stock locations with enough available stock,
    else with a level, else all). `createReservationItems_` checks each reservation alone against
    the level's available quantity (stocked − reserved; backorders skip it) and then adds the sum
    per level to `reserved_quantity`. No managed variant → no reservation.
12. `emitEventStep` `reservation-item.created`, one event per reservation `{ id, order_id }`.
13. `authorizePaymentSessionStep` on the first processable session: the system provider answers
    `{ data: {}, status: "authorized" }`; the session takes that `data` (whatever it held) and
    `status`, `authorized_at` = now; a `payment` row (the session's amount, currency, provider,
    `data` `{}`); `maybeUpdatePaymentCollection_`: authorized amount = the authorized sessions'
    amounts, captured and refunded 0, status `authorized` when the authorized amount covers the
    amount (both rounded to the currency) — and `completed` with `completed_at` when the captured
    amount covers it, which happens for an amount of 0.
14. `addOrderTransactionStep` with the payment's captures (none with the system provider), the
    `orderCreated` hook, `releaseLockStep`.

Events, all in the workflow's group: the workflow's `order.placed` (priority 10) and
`reservation-item.created` (100); the modules' own (internal, 2097151):
`order.order-address.created` per address, `order.order.created`, `order.order-summary.created`,
`order.order-shipping-method.created` and `order.order-shipping.created` per method,
`order.order-line-item.created` and `order.order-item.created` per item, `cart.cart.updated`,
`LinkOrderCart.attached` (source `OrderOrderCartCartLink`), `LinkOrderPaymentCollection.attached`
(`OrderOrderPaymentPaymentCollectionLink`), `inventory.reservation-item.created` per reservation,
`inventory.inventory-level.updated` per level, `payment.payment.created`,
`payment.payment-session.updated`, `payment.payment-collection.updated`. A message's options are
`{ ...defaults, ...options }`, so `order.placed`'s job is `{removeOnComplete, attempts, priority:
10}` (`events.rs`: `emit_prioritized`).

The route: a workflow that did not finish → 409; an error of type payment authorization or
requires-more → 200 `{ type: "cart", cart, error }`; any other error is thrown (400, 404 `Cart with
id '<id>' not found` for an unknown cart). Otherwise `query.graph` of the order with the
request's fields → `{ type: "order", order }` (no statuses: those are the detail workflow's).

## Reading an order

- `GET /store/orders/:id` (unauthenticated: the id is the secret) runs `getOrderDetailWorkflow`:
  the request's fields plus `id`, `status`, `version`, `payment_collections.*`, `fulfillments.*`
  (deduplicated, first place kept), filtered `is_draft_order: false` (unknown → 404 `Order id not
  found: <id>`), then `payment_status` (`getLastPaymentStatus`) and `fulfillment_status`
  (`getLastFulfillmentStatus`) set at the end.
- The fields: `FieldParser` adds `id` at the end of a custom list; `version` is not allowed (it
  is dropped from a request, and only the workflow adds it); `payment_status` and
  `fulfillment_status` are allowed but no column, so the query leaves them out. An order's keys
  are the field list's, in order; `summary` (a relation, read for the order's version) keeps its
  place and is the stored `totals` jsonb as Postgres orders its keys. Seen:
  `fields=customer_id,payment_status,version,status` on the completion answers
  `{customer_id, status, id}`.
- Any total field (`shouldIncludeTotals`: `total`, `subtotal`, ... or `*`) makes the module
  compute `decorateOrderTotals`-style totals on the order and on each item and shipping method
  (with `refundable_total`, `fulfilled_total`, ... per item); `items` are `formatOrder`'s merge of
  `order_item` (as `detail`) into the line item, shipping methods the same with `order_shipping`.
  The default fields have all of that, plus `*items.variant.product` across modules.
- `payment_collections.*` is a `*` level of the payment module. `getLastPaymentStatus` counts the
  collections' statuses, and captured or refunded amounts against the currency's epsilon; a
  status outside its list (`completed`) adds `NaN`. `getLastFulfillmentStatus` with no fulfillment
  is `not_fulfilled`.
- `GET /store/orders` (a customer) runs `getOrdersListWorkflow`: fields plus `id`, `status`,
  `version`, `items.*`, some payment collection and fulfillment fields, which it deletes from each
  row unless the request asked for them; then the two statuses.

## What rustdusa answers, what it leaves to Medusa

`POST /store/carts/:id/complete`, anonymous, no body, only `fields`:
- Creates the order, in one transaction, for an open cart with items and methods without tax
  lines or adjustments, no custom or compare-at price, tax-exclusive prices and whole quantities
  that a JavaScript number holds, live variants and products, shipping profiles covered, no
  credit line or promotion, a total above zero, one `not_paid` collection with exactly one
  `pending` session of `pp_system_default` for the collection's whole amount (enabled in the
  region) and no payment, and for each managed variant one inventory item with enough stock at the
  one stock location of the sales channel (no backorder, no inventory item shared by two items).
  Every row and event above, with the same values.
- Answers the order when the fields are the order's own columns, `summary` and the statuses
  (`orders::order_fields`); otherwise, after the write, forwards the request: Medusa's second run
  finds the order and only reads (the scenario's `complete` step: forwarded answer, rows and events
  from Rust, checked by the identical `created_at` / `completed_at` that only Rust writes).
- A cart that already has its order: the same validations (items, a plain total above zero, one
  collection, processable sessions of enabled providers) and the order's answer, for those fields.

`GET /store/orders/:id`, anonymous, only `fields`, of the same kind; the order not a draft, no
fulfillment, at most one payment collection, nothing captured or refunded, a known status.

Left to Medusa: every error, a logged-in customer, tax lines, adjustments, promotions, credit
lines, a total of zero or less (no authorization; and the collection would be `completed`), other
providers or several sessions, several stock locations or inventory items, backorders, an answer
with totals, items, addresses, shipping methods or payment collections, and the order list with
orders (its row order and the `items.*` it loads and drops were not checked).

**Known gaps:** the lock (Medusa's locking module; rustdusa locks the cart, collection and
inventory level rows); the recorded cases cannot create a session (its collection id is made
during the run), so the order created in Rust is checked by the scenario only.
