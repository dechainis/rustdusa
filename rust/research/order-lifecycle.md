# The order lifecycle and fulfillments in the admin

How Medusa 2.23.1 answers an order's line items, its update, the archive and complete actions and
the creation of a fulfillment for an order, and what rustdusa ports. Ported in
`rust/app/src/admin/order_lifecycle.rs` and `rust/app/src/admin/fulfillments.rs`; checked by
`scenarios/order-lifecycle.json` (three orders made during the run, every write chained) and the
recorded cases `zzzzzzz-order-lifecycle` (reads and the requests Medusa refuses before writing).

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/orders/[id]/route.js`, `archive/`, `complete/`, `cancel/`, `line-items/`,
  `shipping-options/`, `fulfillments/route.js` and its `[fulfillment_id]/` routes, `middlewares.js`,
  `validators.js`, `query-config.js`; `medusa/dist/api/admin/fulfillments/*`
- `core-flows/dist/order/workflows/update-order.js`, `archive-orders.js`, `complete-orders.js`,
  `cancel-order.js`, `create-fulfillment.js`, `create-shipment.js`,
  `mark-order-fulfillment-as-delivered.js`, `cancel-order-fulfillment.js`;
  `core-flows/dist/order/steps/update-orders.js`, `register-order-changes.js`
- `order/dist/services/order-module-service.js` (`archive_`, `completeOrder_`, `cancel_`,
  `updateOrders_`, `registerOrderChange_`, `createOrderChange_`, `confirmOrderChange_`,
  `applyOrderChanges_`), `order/dist/services/actions/register-fulfillment.js`,
  `order/dist/utils/apply-order-changes.js`, `calculate-order-change.js`, `actions/fulfill-item.js`
- `fulfillment/dist/services/fulfillment-module-service.js` (`createFulfillment`)

## Line items: `GET /admin/orders/:id/line-items`

`query.graph` of `order_items` filtered by `order_id` (every version of every item), with the
route's fields (`id, order_id, item_id, version, *item` by default) plus `item_id` and `version`
deduplicated. The route then keeps one row per `item_id`: the one of the highest version, with
`history: { version: { from, to } }` appended (lowest and highest version seen). An unknown order
answers `{ "order_items": [] }`. The rows have no ORDER BY and the answer lists the items in the
order their first row came: rustdusa answers only an order with at most one line item (no query,
or `fields` the generic reader takes), and forwards the filters (`id`, `item_id`, `version`).

## The writes' answers

Update, archive, complete, cancel and the fulfillment routes answer `{ order }` read by a plain
`remoteQuery`/`query.graph` with the request's `fields` (the admin retrieve config): not the
detail workflow (no `payment_status`, no `fulfillments` added). rustdusa reads it with
`orders::read` in `Mode::Graph`, tried before writing so that an order the reader declines (no
billing address, tax lines, credit lines...) goes to Medusa whole.

## Update: `POST /admin/orders/:id`

`updateOrderWorkflow`: the order (status, email, addresses, metadata, locale) read, refused when
canceled or when an address changes country, the email validated (`validateEmail`, stored as
given, not lower-cased). An order with no email and an email given gets a customer found or
created. `updateOrdersStep` passes `{ ...input, user_id, id }` to the module: the internal
service writes what changed (metadata merged: `null` replaces, `""` removes a key) and publishes
`order.order.updated` only when something changed. Then one `update_order` order change per
property given, in the order shipping address, billing address, email, metadata, locale (when it
differs): `registerOrderChange_` makes each change `confirmed` with `confirmed_at` now, the
order's current `version`, `created_by` and `confirmed_by` the user, and one action
`UPDATE_ORDER_PROPERTIES`, `applied: true`, `details: { type, old, new }` (`new` the input as
given, the metadata not merged; `old` the stored value). Events: `order.updated`, plus
`order.order.updated` and `order.order-change.created` / `order.order-change-action.created` for
each change. An empty body writes nothing and publishes only `order.updated`.

Answered: `email` (the order has one, and it differs) and `metadata` (an object or `null` whose
merge differs from the stored value), or nothing. Addresses, `locale`, unknown keys, an unchanged
value and a canceled order go to Medusa.

## Archive and complete

- `archive_` refuses every order that is *not* completed, canceled or draft, with the message
  "Orders ... are completed, canceled, or in draft and cannot be archived" (the condition is the
  opposite of the message; ported as Medusa has it). The workflow emits `order.archived` before
  the step runs; on the refusal the grouped event is dropped.
- `completeOrder_` refuses a canceled order; anything else becomes `completed`.

Both set `status` (and `updated_at`) and publish the workflow's event with `order.order.updated`.
Answered: archive of a completed, canceled or draft order; complete of a pending order. A body
other than none or `{}` (`additional_data`), a refusal and an unknown order go to Medusa.

## Creating a fulfillment: `POST /admin/orders/:id/fulfillments`

`createOrderFulfillmentWorkflow`, seen on Medusa with the manual provider:

1. The order read (items with variants, inventory items, product shipping profiles, shipping
   address, shipping methods), validated: items given, not canceled, items in the order, all of
   one shipping requirement.
2. The shipping option: the body's `shipping_option_id` or the first shipping method's; its
   provider, its service zone's fulfillment set location (the fulfillment's location unless the
   body gives one), its shipping profile, which must be each shipped item's product profile.
3. The reservations of the items. A managed variant's item makes one fulfillment item per
   reservation: `title` the inventory item's title, else the variant title, else the title (`||`:
   empty strings fall through); `sku` likewise; `barcode` the variant barcode or `""`; quantity
   times the required quantity.
4. `createFulfillmentWorkflow`: the fulfillment module creates the `fulfillment_address` from the
   order's shipping address spread without its id, **its `created_at` and `updated_at`
   included** (a fulfillment address dated before its fulfillment), the fulfillment
   (`packed_at` now, `data` the shipping method's, then updated to the provider's `{}`), its
   items and labels. Events: `fulfillment.fulfillment-address.created`,
   `fulfillment.fulfillment.created`, `fulfillment.fulfillment-item.created`.
5. The inventory: `adjustInventoryLevelsStep` takes the quantity off the level's stock
   (`inventory.inventory-level.updated`), each reservation loses it (updated, or soft deleted at
   0; the level's `reserved_quantity` follows, a second `inventory.inventory-level.updated`),
   `reservation-item.updated` / `.deleted` and `inventory-level.updated` with the order id. A
   quantity above the reservation is refused ("Quantity to fulfill exceeds the reserved
   quantity"), but only after the fulfillment was created: Medusa's compensation leaves the
   fulfillment behind, canceled (`canceled_at` set).
6. `registerFulfillment`: `createOrderChange_` (no `change_type`, version + 1, `created_by` the
   user, refused when a pending or requested change exists) with one `FULFILL_ITEM` action per
   item (`reference: "fulfillment"`, `details: { reference_id, quantity }`, the quantity as the
   body's number), then `confirmOrderChange_` (`confirmed`, `confirmed_at`) and
   `applyOrderChanges_`: a new order version. `applyChangesToOrder` writes every item of the order
   (quantity above 0) as a new `order_item` row of the new version, its `unit_price` the line
   item's (`item.unit_price ?? detail.unit_price`, so the copy has a price where the first
   version's row has `null`), the fulfilled quantity added; every shipping method's `order_shipping`
   row copied with its own `created_at` and `updated_at`; adjustments and credit lines copied too;
   a new `order_summary` from `getSummaryFromOrder` (with no transaction and no credit line: paid,
   refunded, credit line and transaction totals 0, the original, current and accounting totals and
   the pending difference the order's total); the order's `version`. The actions are marked
   applied. Events: `order.order-change.created`, `order.order-change-action.created`,
   `order.order-change.updated`; none for the copied rows or the order.
7. The `order_fulfillment` link (`LinkOrderFulfillment.attached`) and `order.fulfillment_created`
   `{ order_id, fulfillment_id, no_notification }` (the last only when given).

Answered in Rust, in one transaction: the manual provider, the option of the order's one shipping
method linked to one location, a shipping address, every item requiring shipping with a live
variant managing inventory through one inventory item (required quantity 1), the product's one
shipping profile the option's, one reservation at that location holding the quantity, and an order
with no change in progress, no transaction, credit line or adjustment, one summary row, whole
quantities and plain prices. The body: `items` (distinct ids, whole quantities) and
`no_notification`. Everything else goes to Medusa: `location_id`, `shipping_option_id`,
`delivery_address`, `metadata`, `additional_data`, unmanaged variants, kits, other providers,
refusals.

## Shipping a fulfillment: `POST /admin/orders/:id/fulfillments/:fulfillment_id/shipments`

`createOrderShipmentWorkflow`: the order read with its fulfillments, refused when canceled, when a
body item is not in the order or the fulfillment is not the order's. The body's item quantities
are not used: `registerShipment` ships each line item of the fulfillment with its fulfillment
item's quantity divided by the inventory item's required quantity (`MathBN.div`: a big number,
written as a string in the action's details, `"1"`; a number when the variant has no inventory
item). The fulfillment module's `createShipment` refuses a shipped, canceled or option-less
fulfillment, then sets `shipped_at` and `marked_shipped_by` and creates the labels. A `SHIP_ITEM`
version as for fulfillments (shipped quantities added). Events: `shipment.created` (`{ id,
no_notification }`), the order change's three, `fulfillment.fulfillment-label.created` per label
and `fulfillment.fulfillment.updated`. No lock (the delivery takes one).

Answered for a body of `items` in the order, at least one label (`safeHttpUrl` URLs of the plain
`http(s)://host/path` kind) and `no_notification`, on an open fulfillment of the order with one
item per line item, each of a live variant with one inventory item of required quantity 1, and an
order the fulfillment port takes for a new version. No labels, `metadata`, `additional_data` and
the rest go to Medusa.

## Left to Medusa

- `POST /admin/orders/:id/cancel`: `cancelOrderWorkflow` cancels the payments (the system
  provider's `cancelPayment`), deletes the reservations, sets the payment collections `canceled`,
  and `createOrderRefundCreditLinesWorkflow` makes an order change with a credit line even for a
  zero amount: a new version with `order_credit_line` rows. Not ported.
- `/admin/fulfillments/:id/shipment` (the standalone route). A standalone fulfillment without a
  shipping option is refused ("Cannot create shipment without a Shipping Option").
- Deliveries (`.../mark-as-delivered`): takes the order lock (`acquireLockStep`), which rustdusa
  would have to share with Medusa (ADR-020); a `DELIVER_ITEM` version with a string quantity and a
  change with no `created_by`.
- Canceling a fulfillment: the reservations are made again (`reservation-item.created`), the
  stock restored, a version that takes the fulfilled quantity back.
- `POST /admin/fulfillments` (and its cancel and shipment), `GET /admin/orders/:id/shipping-options`
  (`listShippingOptionsForOrderWorkflow`, with the option's service zone, location, type,
  provider, rules and an `insufficient_inventory` flag).

## Quirks kept

- The archive's check is the opposite of its message.
- The fulfillment address keeps the order address's dates; the copied `order_shipping` rows keep
  theirs.
- New `order_item` versions carry the line item's unit price.
