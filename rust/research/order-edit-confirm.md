# Order edit confirmation, previews with payments, `version` (batch 9)

What Medusa 2.23.1 does when an order edit is confirmed, how `previewOrderChange` reads an order
that holds payments, and what `version` does on the admin order routes; what rustdusa ports in
`rust/app/src/admin/order_edit_confirm.rs` (the routes in `admin/order_edits.rs` and `main.rs`).
Checked by `scenarios/order-edit-confirm.json` (two orders: one edited twice with an authorized
payment, one edited after its payment was captured) and the recorded cases `zzzzzzzzzzz-edits`.

Sources (under `node_modules/@medusajs/`): `core-flows/dist/order/workflows/order-edit/
confirm-order-edit-request.js`, `order/steps/confirm-order-changes.js`,
`order/workflows/create-or-update-order-payment-collection.js`,
`cart/utils/prepare-confirm-inventory-input.js`, `cart/steps/reserve-inventory.js`,
`reservation/steps/delete-reservations-by-line-items.js`,
`inventory/dist/services/inventory-module.js` (`createReservationItems_`,
`deleteReservationItemsByLineItem_`, `adjustInventoryLevelsForReservations_`,
`ensureInventoryLevels`), `order/dist/services/order-module-service.js` (`previewOrderChange`),
`order/dist/utils/calculate-order-change.js` (`OrderChangeProcessing`, `getSummaryFromOrder`),
`order/dist/utils/apply-order-changes.js`, `order/dist/utils/base-repository-find.js`
(`configurePopulateWhere`), `medusa/dist/api/admin/orders/[id]/route.js`,
`[id]/preview/route.js`, `validators.js` (`AdminGetOrdersOrderParams`),
`core-flows/dist/order/workflows/get-order-detail.js`.

## `previewOrderChange` with transactions and credit lines

`retrieveOrder(id, { select: [id, version, items.detail, summary, total, email], relations:
[transactions, credit_lines] })`. The repository filters `summary`, `credit_lines`, `items` and
`shipping_methods` by the order's version (`configurePopulateWhere`), not `transactions`: every
transaction of the order shows, whatever its version. Transactions serialize as their columns in
definition order with `return`, `exchange`, `claim` (`null`, not loaded) after their keys and
`amount` last. They come with no ORDER BY: rustdusa reads them in id order only when Postgres
stores them in that order (the rule of `version_rows`).

- No active change: the order as loaded, formatted with its totals (`formatOrder`): what
  `crate::store::orders` reads for the detail with `money`, plus the transactions. Confirmed
  changes play no part (the order is read at its version), so an order with earlier changes is
  previewed too.
- One active change: `calculateOrderChange` with the order's transactions. `getSummaryFromOrder`:
  `transaction_total` the sum of the transactions, `paid_total` the positive ones,
  `refunded_total` the negative ones (absolute), `pending_difference` the new total less
  `transaction_total`, `original_order_total` the total before the actions,
  `current_order_total` and `accounting_total` the new total, and `credit_line_total` only the
  credit lines the change adds (lines without an `id` and `CREDIT_LINE_ADD` actions): the order's
  own lines count `0` (seen with the fixture order: a credit line of 5, `credit_line_total: 0`).
  The embedded `order_change.order` shows the transactions and the credit lines unformatted.

## `confirmOrderEditRequestWorkflow`

1. Lock, the order (`fieldsToRefreshOrderEdit`, 404), the active change (`id, status,
   no_notification, actions.*` of a fixed list), `throwIfIsCancelled`,
   `throwIfOrderChangeIsNotActive` (a `pending` change confirms too: no request needed).
2. `previewOrderChangeStep`: the answer `{ order_preview }`, before anything is written.
3. `confirmOrderChanges` → `confirmOrderChange_`: the change `confirmed` (`confirmed_at`,
   `confirmed_by` the user), actions `applied` (their `amount` stays `null`), the new version:
   one `order_item` per item with the actions' quantities, `unit_price` the formatted item's (10
   where the version-1 row had `null`), the shipping rows copied with their own dates, the summary
   of `getSummaryFromOrder` (the preview's, numbers as JavaScript writes them), the order's
   `version`. Credit lines would be copied to the new version too (not ported: declined).
4. The order read again; for each item whose preview carries an `ITEM_UPDATE` (or `ITEM_ADD`)
   action: `deleteReservationsByLineItemsStep` on those items (soft delete, each level's
   `reserved_quantity` lowered once per level), then `reserveInventoryStep` with
   `prepareConfirmInventoryInput`: quantity = new quantity − fulfilled quantity (times the
   inventory item's `required_quantity`), at `location_ids[0]` of the sales channel's locations
   with a level (availability measured before the deletion, but with one location that is the
   location whatever it holds); `createReservationItems_` then checks the level's available
   quantity (after the deletion) and raises the reserved quantity. An item updated to the same
   quantity loses its reservation and gets a new one all the same.
5. `reservation-item.deleted` and `reservation-item.created` (`{ id, order_id }` each).
6. `createOrUpdateOrderPaymentCollectionWorkflow`: pending = the query's `summary` (the new total
   less the requested returns less the transactions). The order's collection in `not_paid`,
   `awaiting`, `authorized`, `partially_authorized` (`isList: false`): none and something pending
   → a new `not_paid` collection; `authorized` (or partially) and something pending → a new
   collection and the old one canceled (its payments not captured get `canceled_at`);
   `not_paid`/`awaiting` and pending ≥ 0 → its `amount` updated (`payment.payment-collection.updated`).
   A captured collection is `completed`: not in the list, so a new collection for what is pending.
7. `order-edit.confirmed` `{ order_id, actions: [{ id, order_id, return_id, action, details,
   reference, reference_id, internal_note }], no_notification }` (the change's, `null` unless set
   by the request).

Events of one confirmation (as a multiset): `order.order-change.updated`,
`order.order-change-action.updated` per action, `order.order-item.created` per item,
`order.order-shipping.created` per method, `order.order-summary.created`, `order.order.updated`,
`inventory.inventory-level.updated` per level touched by the deletion and again per level of the
creation, `inventory.reservation-item.deleted` / `.created` each, the payment events, then the
workflow events above.

### What rustdusa answers

An `edit` change with only `ITEM_UPDATE` actions setting a whole quantity (the core's
`simple_update`), actions stored in `ordering` order, on an order the preview builds, with no
credit line, adjustment or other active change, one summary, plain prices; every updated variant
either not managing inventory or managing it with one inventory item and a level at the sales
channel's one stock location, no backorders, enough stock, one reservation per level; a whole
pending amount; a collection branch among: none, one `authorized` with nothing captured, one
`not_paid`/`awaiting` whose amount changes. The order edit routes now preview orders with
payments too (`previewable` and the answers of the item and request routes use this module).

Left to Medusa: added items (`ITEM_ADD`), prices or metadata in an update, shipping methods,
promotions, tax lines with a change, credit lines on confirmation, several locations or
inventory items, backorders, a `partially_authorized` collection, a collection updated to the
amount it has.

## `DELETE /admin/order-edits/:id` with actions

`cancelBeginOrderEditWorkflow` reads the change with `actions.*`, deletes the shipping methods of
its `SHIPPING_ADD` actions, `softDeleteOrderChanges([id])` (the cascade soft deletes the
actions too) and emits `order-edit.canceled` `{ order_id, actions }` (the actions as `actions.*`
serializes them). rustdusa answers a change whose actions are all `ITEM_UPDATE` (no shipping
method to delete), stored in `ordering` order: the change and its actions soft deleted,
`order.order-change.deleted`, `order.order-change-action.deleted` per action, and the workflow
event.

## `version`

`AdminGetOrdersOrderParams.version` is `z.preprocess(parseInt)` into `z.number().optional()`.

- `GET /admin/orders/:id`: `getOrderDetailWorkflow` passes it as a filter: items, shipping
  methods, summary and credit lines of that version, while the order's own `version` field stays
  the current one (seen: `?version=1` on an order at version 3 shows `version: 3`, the version-1
  items and summary). rustdusa answers a version equal to the current one (the same bytes as
  without it, `a-orders-022`/`025`) and a missing order (404 whatever the version); an older
  version goes to Medusa.
- `GET /admin/orders/:id/preview` validates it and never reads it; `POST /admin/orders/:id`
  validates it and its `query.graph` reads only `fields`: rustdusa leaves a valid one out.
- `GET /admin/orders/export` is the detail route with the id `export` (404).
