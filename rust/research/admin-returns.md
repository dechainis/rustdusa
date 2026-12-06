# Admin returns

How Medusa 2.23.1 answers the 22 routes of `/admin/returns`, and what rustdusa ports. Ported in
`rust/app/src/admin/returns.rs`; checked by the recorded cases `zzzzzzz-admin-returns` and the
scenario `scenarios/admin-returns.json` (an order made by checkout, fulfilled, then returns begun,
requested, confirmed, canceled).

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/returns/` (`route.js`, `[id]/**/route.js`, `middlewares.js`,
  `validators.js`, `query-config.js`)
- `core-flows/dist/order/workflows/return/*.js` (one workflow per route, below),
  `order/utils/order-validation.js`, `order/workflows/create-order-change-actions.js`,
  `order/steps/` (`create-returns`, `create-order-change`, `delete-returns`,
  `delete-order-changes`, `delete-order-shipping-methods`)
- `order/dist/services/order-module-service.js` (`retrieveOrder`, `listReturns`,
  `listAndCountReturns`, `shouldIncludeTotals`), `order/dist/utils/transform-order.js`
  (`formatOrder`, `formatReturn`), `order/dist/utils/base-repository-find.js` (the order module's
  own `find` / `findAndCount`), `order/dist/models/return.js`, `order-change.js` (cascades)
- `framework/dist/zod/zod-helpers.js` (the body validator makes the top level `strict()`)
- Lab runs of the reference Medusa on a copy of the fixture (answers, rows and events).

## Routes and workflows

| Route | Workflow | Answer |
| --- | --- | --- |
| `GET /admin/returns` | `remoteQuery` `returns` | `{ returns, count, offset, limit }` |
| `GET /admin/returns/:id` | `remoteQuery` `return`, `throwIfKeyNotFound` | `{ return }` |
| `POST /admin/returns` | `beginReturnOrderWorkflow` | `{ order: retrieveOrder(order_id), return }` |
| `POST /admin/returns/:id` | `updateReturnWorkflow` | `{ order_preview, return }` |
| `POST /:id/cancel` | `cancelReturnWorkflow` | `{ return: undefined }` = `{}` |
| `POST /:id/request` | `confirmReturnRequestWorkflow` | `{ order_preview, return }` |
| `DELETE /:id/request` | `cancelReturnRequestWorkflow` | `{ id, object: "return", deleted: true }` |
| `POST /:id/request-items` | `requestItemReturnWorkflow` | `{ order_preview, return }` |
| `POST /:id/request-items/:action_id` | `updateRequestItemReturnWorkflow` | same |
| `DELETE /:id/request-items/:action_id` | `removeItemReturnActionWorkflow` | same |
| `POST /:id/receive` | `beginReceiveReturnWorkflow` | `{ order: retrieveOrder, return }` |
| `DELETE /:id/receive` | `cancelReturnReceiveWorkflow` | `{ id, object, deleted }` |
| `POST /:id/receive/confirm` | `confirmReturnReceiveWorkflow` | `{ order_preview, return }` |
| `POST /:id/receive-items` | `receiveItemReturnRequestWorkflow` | same |
| `POST /:id/receive-items/:action_id` | `updateReceiveItemReturnRequestWorkflow` | same |
| `DELETE /:id/receive-items/:action_id` | `removeItemReceiveReturnActionWorkflow` | same |
| `POST /:id/dismiss-items` | `dismissItemReturnRequestWorkflow` | same |
| `POST /:id/dismiss-items/:action_id` | `updateReceiveItemReturnRequestWorkflow` | same |
| `DELETE /:id/dismiss-items/:action_id` | `removeItemReturnActionWorkflow` | same |
| `POST /:id/shipping-method` | `createReturnShippingMethodWorkflow` | same |
| `POST /:id/shipping-method/:action_id` | `updateReturnShippingMethodWorkflow` | same |
| `DELETE /:id/shipping-method/:action_id` | `removeReturnShippingMethodWorkflow` | same |

`order_preview` is `previewOrderChangeStep`: the order with its pending change applied by the
order module's action engine, with totals. That is the order change core (slot 1's
`order_changes.rs`); every answer with it goes to Medusa here.

Middlewares: `authorize(...)` (a no-op without the RBAC module), the bodies' zod schemas
(top level strict: an unknown key is a 400; nested objects strip unknown keys), and for the GETs
and most writes `validateAndTransformQuery` (`fields`; the list also takes `id`, `order_id`,
`status`, `created_at`, `updated_at`, `deleted_at`, `limit` (default **15**, the validator's
`createFindParams`, which wins over the config's `defaultLimit: 20`), `offset`, `order`).
`DELETE /:id/request` and `DELETE /:id/receive` validate no query.

## Reads

`defaultAdminReturnFields`: `id, order_id, exchange_id, claim_id, display_id, location_id,
order_version, status, metadata, no_notification, refund_amount, created_by, created_at,
updated_at, canceled_at, requested_at, received_at`; the retrieve adds `items.*`,
`items.reason.*`.

- `exchange_id` and `claim_id` are `persist: false` keys of one-to-one relations: the serializer
  leaves them out when null (every answer of the lab), so the generic reader's rule for such keys
  applies. A return of a claim or an exchange goes to Medusa.
- `fields=*` answers the same keys as the defaults (not every column: no `deleted_at`, no
  `raw_refund_amount`). Not understood: declined.
- The order module's `find` (the retrieve: `listReturns` without a limit, joined strategy)
  always populates the return's `order` and `order.items` (the items of the order's current
  version, `version = o1.version`), and `formatOrder` → `formatReturn` sets on each return item
  `detail = <that order item>.detail`, the `order_item` row as `formatOrder` writes it (the same
  keys as the Store order's item detail, `store::orders::order_item_detail`). The answer keeps
  `detail` though no field asks for it; `order` itself is filtered out. A return item thus reads
  `id, note, metadata, reason_id, return_id, item_id, raw_quantity, raw_received_quantity,
  raw_damaged_quantity, created_at, updated_at, deleted_at, reason, item: { id }, quantity,
  received_quantity, damaged_quantity, detail`: `reason` and `item` come after `deleted_at`
  whether the reason is set or not, not at their places in the model where the generic reader
  writes them (`place_item_references` moves them; the list does the same, without `detail`).
- The list (`listAndCountReturns` → `findAndCount`, select-in) populates `order` without its items:
  `formatReturn` finds no order item and sets `detail = undefined` (left out).
- `formatOrder` ends with `createRawPropertiesFromBigNumber` and, when `shouldIncludeTotals`
  (`*` or a total name in the select), `decorateCartTotals`. A return with a `refund_amount`
  is declined (not seen in the lab); totals fields are not columns and are declined.

Ported: the list and the retrieve with `fields` among those columns and `*items` (optionally
`*items.reason`), `limit`, `offset`; ordered by id (the order module's `find` adds
`orderBy: { id: "ASC" }`). Filters, `order`, `q`, `*`, `order.*`, explicit item fields
(`items.id`: Medusa still adds `detail`, not checked) go to Medusa.

## Writes: the refusals before any write

Every `:id` workflow starts with `useRemoteQueryStep({ entry_point: "return", list: false,
throw_if_key_not_found: true })`: `404 {"type":"not_found","message":"Return id not found:
<id>"}` before anything else, for any body the validator takes. `beginReturnOrderWorkflow` reads
the order the same way (`404 Order id not found: <id>`), then `throwIfOrderIsCancelled`
(`order.status === "canceled"` → `400 invalid_data Order with id <id> has been canceled.`).

The order change workflows (request, receive and dismiss items, the cancel of a request) then read
the order (`orders`, `throw_if_key_not_found`) and the return's active change
(`order_change` filtered by `order_id`, `return_id`, `status` in `pending`/`requested`,
`list: false`: the first row), and check, in this order:
1. `throwIfIsCancelled(order, "Order")`: `order.canceled_at` set → `400 invalid_data Order with id
   <id> has been canceled.`
2. `throwIfIsCancelled(orderReturn, "Return")` → `400 invalid_data Return with id <id> has been
   canceled.`
3. `throwIfOrderChangeIsNotActive`: none → `400 invalid_data An active Order Change is required to
   proceed`; one with `canceled_at`, `confirmed_at` or `declined_at` → `Order change <id> is not
   active to be modified` (not ported).

`beginReceiveReturnWorkflow` checks only 1 and 2; `cancelReturnWorkflow` only 2 (then its
fulfillments and received items, not ported). **This guard is the generic core of every order
change workflow** (claims, exchanges and order edits use the same `throwIfIsCancelled` /
`throwIfOrderChangeIsNotActive` on the same three reads): `checked` and `active_changes` in
`returns.rs` are written to move into `order_changes.rs` as they are.

Not ported, because Medusa writes before refusing:
- `POST /admin/returns` on an order with a change in progress: `createReturnsStep` inserts the
  return, then `createOrderChangeStep` throws `400 Order (<id>) already has an existing active
  order change`; the compensation removes the return but its `display_id` (a sequence) is spent
  (lab: the next return got 3, not 2).
- `POST /:id/shipping-method` on a return without an active change: `500 unknown_error` (lab).
- `POST /:id/receive/confirm` after receiving items of a return created by the admin flow:
  `500 unknown_error` after writing (lab: a new `order_summary` row, soft-deleted, and the
  summary updated).

## `DELETE /admin/returns/:id/request`

`cancelReturnRequestWorkflow`: the reads and checks above, then in parallel
`deleteReturnsStep([return])`, `deleteOrderChangesStep([change])` and
`deleteOrderShippingMethods(<reference_id of the change's SHIPPING_ADD actions>)`. Soft deletes
with cascades: the return cascades to its `items`, `shipping_methods` (`order_shipping`) and
`transactions`; the change to its `actions`. Rows: `deleted_at` and `updated_at` set to now.
Events (module events of the workflow's group, in the lab's order): `order.return.deleted`,
`order.order-change.deleted`, one `order.order-change-action.deleted` per action.

Ported for a change with one active row, no `SHIPPING_ADD` action, no soft-deleted action, and a
return with no items, shipping rows or transactions (a begun return with requested items, the
admin's usual case before confirming). Anything else goes to Medusa.

## Left to Medusa (all with the order change engine or the order's totals)

- `POST /admin/returns` success: `retrieveOrder(order_id)` with no config is every column, the
  default relations (items with their detail, shipping methods, credit lines), the active
  `order_change` (with `order: { id }`) and **totals** (`shouldIncludeTotals` treats no select as
  `*`), about 13 kB; plus the return.
- `POST /:id/receive` success: the same `order`.
- Every `order_preview` answer, `POST /:id/cancel` success (an order change with
  `CANCEL_RETURN_ITEM` confirmed at once, a new order version, summary rows).
