# Draft order writes (admin)

How Medusa 2.23.1 answers the draft order writes other than the delete, and what rustdusa ports.
Ported in `rust/app/src/admin/draft_order_writes.rs` on the shared order change core
(`rust/app/src/order_changes.rs`, [order-changes.md](order-changes.md)); checked by the recorded
cases `zzzzzzzz-draft-orders` and `scenarios/draft-order-writes.json`. The reads and the delete:
[draft-orders.md](draft-orders.md).

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/draft-orders/` (`route.js`, `[id]/route.js`, `[id]/convert-to-order`,
  every `[id]/edit/**/route.js`, `validators.js`, `middlewares.js`, `helpers.js`)
- `core-flows/dist/draft-order/workflows/*.js`, `draft-order/steps/validate-draft-order*.js`,
  `update-draft-order-promotions.js`, `draft-order/utils/validation.js`, `utils/fields.js`
- `core-flows/dist/order/workflows/create-or-update-order-payment-collection.js`,
  `order/steps/register-order-changes.js`, `delete-order-changes.js`,
  `order/utils/order-validation.js` (`throwIfOrderChangeIsNotActive`)
- `order/dist/services/order-module-service.js` (`previewOrderChange`, `registerOrderChange_`)

## The routes

| Route | Workflow | Answer |
|---|---|---|
| `POST /admin/draft-orders` | `createOrderWorkflow` | `{ draft_order }` (remote query, retrieve fields) |
| `POST /admin/draft-orders/:id` | `updateDraftOrderWorkflow` | `{ draft_order }` (`query.graph`, retrieve fields) |
| `POST /admin/draft-orders/:id/convert-to-order` | `convertDraftOrderWorkflow` | `{ order }` (`query.graph`) |
| `POST /admin/draft-orders/:id/edit` | `beginDraftOrderEditWorkflow` | `{ draft_order_preview }` |
| `DELETE /admin/draft-orders/:id/edit` | `cancelDraftOrderEditWorkflow` | `{ id, object: "draft-order-edit", deleted: true }` |
| `POST /admin/draft-orders/:id/edit/request` | `requestDraftOrderEditWorkflow` | `{ draft_order_preview }` |
| `POST /admin/draft-orders/:id/edit/confirm` | `confirmDraftOrderEditWorkflow` | `{ draft_order_preview }` |
| `POST /admin/draft-orders/:id/edit/items` | `addDraftOrderItemsWorkflow` | preview |
| `POST`/`DELETE .../edit/items/:action_id` | `update`/`removeDraftOrderActionItemWorkflow` | preview |
| `POST .../edit/items/item/:item_id` | `updateDraftOrderItemWorkflow` | preview |
| `POST`/`DELETE .../edit/promotions` | `addDraftOrderPromotionWorkflow`, `removeDraftOrderPromotionsWorkflow` | preview |
| `POST .../edit/shipping-methods` | `addDraftOrderShippingMethodsWorkflow` | preview |
| `POST`/`DELETE .../edit/shipping-methods/:action_id` | action update / removal | preview |
| `POST`/`DELETE .../edit/shipping-methods/method/:method_id` | method update / removal | preview |

Bodies: `validateAndTransformBody` makes the top level strict (`zodSchema.strict()`); nested
objects strip unknown keys. Only `AdminCreateDraftOrder` is strict by itself. begin, cancel,
request, confirm and the deletions have no body middleware (the body is ignored). update and
convert also run `validateAndTransformQuery(createSelectParams())`.

## The refusals

Each workflow takes Medusa's lock on the order id (`timeout: 2, ttl: 10`) and reads the order with
`useRemoteQueryStep` (`throw_if_key_not_found`): `404 Order id not found: <id>` (the same message
`useQueryGraphStep` gives). Then:

- begin, update and convert: `validateDraftOrderStep`, `400 Order <id> is not a draft order` when
  `status !== "draft" && !is_draft_order` (an order with either passes);
- every other edit route: the active change (`pending` or `requested`, `list: false`), then
  `validateDraftOrderChangeStep`: `throwIfNotDraftOrder` (`400 Order is not a draft`, same
  condition), then `throwIfOrderChangeIsNotActive` (`400 An active Order Change is required to
  proceed`; a change with `canceled_at`, `confirmed_at` or `declined_at` is `Order change <id> is
  not active to be modified`).

The begin workflow does not read the change: the module's `createOrderChange_` refuses a second
active change (`400 Order (<id>) already has an existing active order change`).

## Begin

`createOrderChangeStep({ change_type: "edit", order_id, created_by, description, internal_note })`:
the route passes only `order_id`, so the others are undefined. Event
`order.order-change.created`. Then `previewOrderChangeStep` (the same preview as an order edit's:
`order_changes::preview`).

## Cancel

The change's `PROMOTION_ADD` and `PROMOTION_REMOVE` actions give the codes to keep;
`updateDraftOrderPromotionsStep(REPLACE)` lists the order's promotion links and dismisses them all
before creating the kept ones (with no link and no code it writes nothing).
`deleteOrderChangesStep` soft deletes the change (`order.order-change.deleted`), in parallel with
`deleteOrderShippingMethods` of the `SHIPPING_ADD` actions; `SHIPPING_UPDATE` actions are
restored. No workflow event (unlike the order edit's `order-edit.canceled`).

## Request

`updateOrderChangesStep([{ id, status: "requested", requested_at, requested_by }])` (event
`order.order-change.updated`; no workflow event), then
`createOrUpdateOrderPaymentCollectionWorkflow`: the stored summary's
`raw_pending_difference ?? pending_difference`; an existing collection (`not_paid`, `awaiting`,
`authorized`, `partially_authorized`) is updated or, when authorized, canceled and recreated; a new
one is created when the pending amount is above zero. Then the preview.

## Update an item

`ITEM_UPDATE` with `details: { reference_id, quantity, unit_price, compare_at_unit_price,
quantity_diff, metadata }` (undefined keys dropped; `quantity_diff` a BigNumber of the new quantity
minus the version's) through `createOrderChangeActionsWorkflow`
(`order.order-change-action.created`), then `refreshPendingDraftOrderShippingMethodsWorkflow`
(recomputes calculated prices of the change's `SHIPPING_ADD` methods only), the adjustments when
the order has promotions, the preview. The same action an order edit writes.

## Update, convert, create

- `updateDraftOrderWorkflow`: `updateOrders` with the body (addresses merged over the stored ones),
  one confirmed `update_order` change per field given (`registerOrderChange_`: version = the
  order's, an applied `UPDATE_ORDER_PROPERTIES` action), shipping method refreshes and tax lines
  when an address changes, translations when the locale changes, `order.updated`, the preview; the
  answer is `query.graph` with the retrieve fields (not the detail workflow the GET uses).
- `convertDraftOrderWorkflow`: tax lines, reservations (`reservation-item.created`), status
  `pending` and `is_draft_order = false`, `order.placed`; the answer is `query.graph` of `orders`.
- `createOrderWorkflow`: sales channel, region and customer found (or created) in parallel,
  prices, inventory, tax lines, adjustments.

## What rustdusa answers

- Every route's refusals above, once its body validates (strictly, nested objects included) and
  with no query string, cookie or other credential.
- Begin: the change and the preview, on a `draft` with no active change whose preview the core
  builds (no promotion; an order the order reader reads; checked before writing).
- Cancel: an active change with no action, on an order with no promotion link.
- Request: on a change the core previews, an order with no payment collection link and a stored
  pending difference not above zero.
- An item's quantity: a whole quantity from 1 with an optional `internal_note`, when
  `order_changes::previewable` holds.

Left to Medusa: creating, the success of update, convert, confirm, adding items, item actions,
promotions and shipping methods; several active changes; a change with a timestamp that makes it
inactive; prices or metadata in an item update; a request that would create or update a payment
collection.
