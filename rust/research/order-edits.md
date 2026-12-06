# Order edits

How Medusa 2.23.1 answers the order edit routes and `POST /admin/order-changes/:id`, and what
rustdusa ports. Ported in `rust/app/src/admin/order_edits.rs` on the shared core
`rust/app/src/order_changes.rs` ([order-changes.md](order-changes.md)); checked by
`scenarios/order-edits.json` and the recorded cases `zzzzzzz-order-edits`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/order-edits/` (`route.js`, `[id]/route.js`, `[id]/request`,
  `[id]/confirm`, `[id]/items`, `[id]/items/[action_id]`, `[id]/items/item/[item_id]`,
  `[id]/shipping-method*`, `validators.js`, `middlewares.js`, `query-config.js`),
  `admin/order-changes/` (`[id]/route.js`, `validators.js`, `middlewares.js`, `query-config.js`)
- `core-flows/dist/order/workflows/order-edit/*.js` and `utils/fields.js`
  (`fieldsToRefreshOrderEdit`), `order/utils/order-validation.js`,
  `order/workflows/update-order-change.js`, `on-carry-promotions-flag-set.js`

## The routes

Every body goes through `validateAndTransformBody` (strict: an unknown key is `400 Invalid
request: Unrecognized fields: '<key>'`). `authorize` checks `order_change` permissions (only with
the RBAC module). Each workflow takes Medusa's lock on the order id (`timeout: 2, ttl: 10`).

| Route | Workflow | Answer |
|---|---|---|
| `POST /admin/order-edits` | `beginOrderEditOrderWorkflow` | `{ order_change }`, the module's `createOrderChange` serialization |
| `DELETE /admin/order-edits/:id` | `cancelBeginOrderEditWorkflow` | `{ id, object: "order-edit", deleted: true }` |
| `POST /admin/order-edits/:id/request` | `requestOrderEditRequestWorkflow` | `{ order_preview }` |
| `POST /admin/order-edits/:id/confirm` | `confirmOrderEditRequestWorkflow` | `{ order_preview }` |
| `POST /admin/order-edits/:id/items` | `orderEditAddNewItemWorkflow` | `{ order_preview }` |
| `POST /admin/order-edits/:id/items/:action_id` | `updateOrderEditAddItemWorkflow` | `{ order_preview }` |
| `DELETE /admin/order-edits/:id/items/:action_id` | `removeItemOrderEditActionWorkflow` | `{ order_preview }` |
| `POST /admin/order-edits/:id/items/item/:item_id` | `orderEditUpdateItemQuantityWorkflow` | `{ order_preview }` |
| `POST/DELETE /admin/order-edits/:id/shipping-method[/:action_id]` | shipping method workflows | `{ order_preview }` |
| `POST /admin/order-changes/:id` | `updateOrderChangeWorkflow`, then `query.graph` | `{ order_change }` |

The order edit workflows read the order with `useQueryGraphStep` and `throwIfKeyNotFound`
(`404 Order id not found: <id>`), then the active change (`id, status, version, actions.*`), then
validate: `throwIfIsCancelled(order)` (the order's `canceled_at`: `400 Order with id <id> has been
canceled.`) and `throwIfOrderChangeIsNotActive` (`400 An active Order Change is required to
proceed`). The begin workflow checks `status === "canceled"` instead and lets the module refuse a
second active change. The shipping method creation reads with `useRemoteQueryStep` and the
shipping method removal reads no order: their refusals differ.

### Begin

`createOrderChangeStep({ change_type: "edit", order_id, created_by, description, internal_note })`.
The route passes the body, which the schema forbids to hold `created_by`: it is always `null`;
`metadata` is validated and ignored. Event: `order.order-change.created`.

### Update an item's quantity

The transform finds the item in the order's current version (`items.*`; a missing one throws a
`TypeError`, 500) and writes one `ITEM_UPDATE` action with `details: { reference_id, quantity,
unit_price, compare_at_unit_price, quantity_diff, metadata }` (undefined keys dropped;
`quantity_diff` = the new quantity minus the version's, not the preview's) and the body's
`internal_note`. Event: `order.order-change-action.created`. Then
`computeAdjustmentsForPreviewWorkflow` (nothing written without promotions and carry-over) and the
preview. The preview validates the action only after it is written: a quantity below the fulfilled
one answers 400 and leaves the action.

### Request

`updateOrderChangesStep([{ id, status: "requested", requested_at: new Date(), requested_by:
<actor>, no_notification }])` (`no_notification` undefined leaves the column), then the event
`order-edit.requested` with `{ order_id, actions: <the change's actions.*>, no_notification? }`,
then the preview. Event `order.order-change.updated`. Requesting a requested change again works the
same (new `requested_at`).

### Cancel

The active change's `SHIPPING_ADD` actions name order shipping methods to delete; the change is soft
deleted (with its actions, by cascade); `order-edit.canceled` with `{ order_id, actions }`; module
event `order.order-change.deleted`.

### `POST /admin/order-changes/:id`

Body `{ carry_over_promotions?: boolean | null, internal_note?: string | null }`, query
`AdminOrderChangeParams` with the retrieve config (defaults with `*actions`). `updateOrderChangesStep`
(a missing change: `404 OrderChange with id "<id>" not found`), then, when
`carry_over_promotions` is a boolean, `onCarryPromotionsFlagSet`. The answer is `query.graph` of the
change with the request's fields. It works on a change of any status (a confirmed one included).
Event `order.order-change.updated`.

## What rustdusa answers

- Begin: the change, the 404 of a missing order and the 400 of an order with an active change.
- Item quantity: a whole quantity from 1 with an optional `internal_note` on an existing item,
  with the preview, when `order_changes::previewable` holds before writing.
- Request: the update, the events and the preview, on the same condition.
- Cancel: a change with no action.
- Confirm, add items, update or remove an item action: only the 404 and the "no active change"
  400, after validating the body.
- `POST /admin/order-changes/:id`: a body with only `internal_note` that changes it, on a change
  whose actions have no amount; the 404.

Left to Medusa: any query string, a cookie, a canceled order, several active changes, `unit_price`,
`compare_at_unit_price` or `metadata` in an item update, a quantity of 0 or not whole,
`carry_over_promotions`, an `internal_note` equal to the stored one (whether the ORM writes and
publishes was not checked), a change with actions on cancel, every confirmation, added items,
shipping methods, and every preview `order_changes::preview` does not build.

## Behaviour of Medusa kept

- Confirming an edit (Medusa's) cancels the order's payment collection and creates a new one
  (seen in the scenario: two collections, the first `canceled`), and replaces the reservations.
- The preview of an order with an active change embeds the change with the order entity as the
  module loaded it (unformatted rows, `summary` as a list), beside the formatted order.
- `quantity_diff` is computed against the order's version, not against earlier actions of the
  same change (`+1` then `−1` for 2 → 3 → 1), while the preview's amounts follow the actions in
  order (`+10`, then `−20` for a price of 10).
