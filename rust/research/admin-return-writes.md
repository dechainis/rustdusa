# Admin returns past their refusals, and workflow execution step results

What Medusa 2.23.1 writes and answers on the order change routes of `/admin/returns` once their
refusals pass, what rustdusa ports (`rust/app/src/admin/return_writes.rs`), and the
`steps/success|failure` routes of `/admin/workflows-executions`
(`rust/app/src/admin/workflow_execution_writes.rs`). Checked by `scenarios/admin-return-writes.json`
(an order made by checkout, fulfilled, a return begun, items requested, updated, removed and
requested again, the request confirmed, a receive begun, items received and dismissed, actions
updated, the receive canceled, a second receive with an action removed) and the recorded cases
`zzzzzzzz-returns-workflows`. The refusals and the reads are in `admin-returns.md`.

Sources (under `node_modules/@medusajs/`): `core-flows/dist/order/workflows/return/*.js`
(`request-item-return`, `receive-item-return-request`, `dismiss-item-return-request`,
`update-request-item-return`, `update-receive-item-return-request`, `remove-item-return-action`,
`remove-item-receive-return-action`, `update-return`, `cancel-receive-return`, `refresh-shipping`,
`confirm-return-request`, `begin-return`, `begin-receive-return`),
`core-flows/dist/order/utils/order-validation.js`, `validate-return-reason.js`,
`core-flows/dist/order/workflows/create-order-change-actions.js`,
`order/steps/update-order-change-actions.js`, `delete-order-change-actions.js`,
`order/dist/utils/actions/{return-item,receive-return-item,receive-damaged-return-item}.js`,
`order/dist/utils/calculate-order-change.js`, `order/dist/services/order-module-service.js`
(`previewOrderChange`, `addOrderAction_`), `medusa/dist/api/admin/returns/**/route.js`,
`medusa/dist/api/admin/workflows-executions/**`, `workflow-engine-redis/dist/services/
workflow-orchestrator.js` (`setStepSuccess`), `workflows-sdk/dist/helper/workflow-export.js`,
`orchestration/dist/workflow/local-workflow.js`, `utils/dist/common/medusa-container.js`; lab runs
of the reference Medusa (answers, rows, events of every step of the scenario).

## The items routes

`request-items` (`RETURN_ITEM`), `receive-items` (`RECEIVE_RETURN_ITEM`), `dismiss-items`
(`RECEIVE_DAMAGED_RETURN_ITEM`): the return (404), the order, the return's active change
(`list: false`: the first row), then the validation step: `throwIfIsCancelled` (order, return),
`throwIfOrderChangeIsNotActive`, then
- request: `throwIfItemsDoesNotExistsInOrder` (`400 Items with ids <ids> does not exist in order
  with id <id>.`, the order's items of its current version) and `validateReturnReasons`;
- receive, dismiss: `throwIfItemsDoesNotExistsInReturn` (`400 Items with ids <ids> does not exist
  in Return with id <id>.`, the return's live `return_item` rows by `item_id`).

Then `createOrderChangeActionsWorkflow` (`addOrderAction`: one row per item, `ordering` from the
sequence, `order_id` and `version` from the change, `return_id`, `reference: "return"`,
`reference_id: <return id>`, `internal_note`; `details` `{ reference_id, reason_id, quantity,
metadata }` for a request, `{ reference_id, quantity }` otherwise, undefined keys left out; the
item's `description` is dropped), one `order.order-change-action.created` per row; the request
also runs `refreshReturnShippingWorkflow` (a no-op without a `SHIPPING_ADD` action); then
`previewOrderChangeStep`. The actions' `validate` runs only there, **after** the rows were written:
`Cannot request to return more items than what was fulfilled for item <id>.` (requested ≤
fulfilled − requested − received − dismissed), `Cannot receive more items than what was requested
to be returned for item <id>.` (received or dismissed ≤ requested). The compensation deletes the
rows, no event is published, but the `ordering` sequence value is spent (lab: the next action got
`ordering` 4, not 3).

## The preview of a return change

`previewOrderChange` as in `order-changes.md`, with the return actions' `operation` on the item's
`detail` (the formatted item's top-level quantities are not touched):
- `RETURN_ITEM`: `return_requested_quantity += q`;
- `RECEIVE_RETURN_ITEM`: `return_received_quantity += q`, `return_requested_quantity -= q`;
- `RECEIVE_DAMAGED_RETURN_ITEM`: `return_dismissed_quantity += q`, `return_requested_quantity -= q`,
  `written_off_quantity += q`.
Each returns `unit_price × q` as the action's `amount`. The embedded `order_change.order.summary[0]
.totals.pending_difference` is not the stored value: `formatOrder` makes the order's `summary` the
very `totals` object of that row and `decorateCartTotals` rewrites its `pending_difference` (total
− requested returns − transactions), so once a return is requested the embedded entity shows the
recomputed value (lab: 20, stored 40). `decorateCartTotals` then reads the
detail's quantities (`return_requested_total`, `return_received_total`, ...): requesting leaves the
order's total as it is, receiving and dismissing lower it (lab: 40 → 30 → 20).
`getSummaryFromOrder`: `original_order_total` the total before, `current_order_total`,
`pending_difference` and `accounting_total` the new total. The embedded `order_change` carries
the change's `return_id`.

## Updating and removing an action

- `POST request-items/:action_id` (`updateRequestItemReturnWorkflow`; it reads the **order's**
  active change, its `claim_id` filter being undefined) and `POST receive-items/:action_id`,
  `POST dismiss-items/:action_id` (`updateReceiveItemReturnRequestWorkflow`): an action id not in
  the change, or of another type, throws a plain `Error` → `500 unknown_error` (before writing).
  `updateOrderChangeActions` merges `details` (`quantity: data.quantity ?? old`, and for a
  request `reason_id` when defined) and sets `internal_note`; `order.order-change-action.updated`.
- `DELETE request-items/:action_id` and `DELETE dismiss-items/:action_id`
  (`removeItemReturnActionWorkflow`: a `RETURN_ITEM` action, as Medusa routes it even for
  dismiss), `DELETE receive-items/:action_id` (`removeItemReceiveReturnActionWorkflow`: a receive
  or dismiss action): `softDeleteOrderChangeActions`. Seen in the lab: the row gets `deleted_at`,
  `updated_at` **and loses its `return_id`** (null). `order.order-change-action.deleted`. The
  request's removal of its last item with a `SHIPPING_ADD` also removes the shipping method.

## `POST /admin/returns/:id`

`updateReturnWorkflow`: the return (404), its active change; `throwIfIsCancelled(return)`,
`throwIfOrderChangeIsNotActive` (the order's cancellation is not checked); `updateReturnsStep`
(`location_id`, `no_notification`, `metadata`), `order.return.updated`; the preview.

## `DELETE /admin/returns/:id/receive`

`cancelReturnReceiveWorkflow`: the guard (order, return, change), `deleteOrderChangesStep`: the
change soft-deleted with its actions by cascade; `{ id: <return id>, object: "return", deleted:
true }`. Events: `order.order-change.deleted`, one `order.order-change-action.deleted` per live
action. An action removed before is soft-deleted **again** (its `deleted_at` and `updated_at`
move) and published as `order.order-change-action.updated` (lab).

`return_id` on soft-deleted actions (lab runs, cause not found in the source): a removed action
(`softDeleteOrderChangeActions`) always ends with `return_id` null; an action deleted by the
change's cascade keeps it, unless it had been updated before (then null too). An update alone
leaves it (a later preview still shows it). rustdusa nulls it on a removal and sends a receive's
cancel with an updated action to Medusa.

## What rustdusa ports

For a return whose order has exactly one active change, the return's own (not confirmed,
declined or canceled), of type `return_request` (request routes) or `return_receive` (receive
and dismiss routes), with no `SHIPPING_ADD` and no soft-deleted action, on an order the preview
builds (no tax line, adjustment, promotion, credit line, transaction; items and shipping methods
in id order):
- the three items routes, for whole quantities from 1, items that all name a reason (which exist
  and have no children) or none does; the refusals (items not in the order or the return, unknown
  reasons) answered before writing; a body whose actions would not validate goes to Medusa;
- the action updates with an `internal_note` and maybe a whole `quantity` (no reason, no
  metadata), the removals, and the 500 of an action id not in the change or of another type;
- the return's update of `no_notification` and of `metadata` on a return without metadata;
- the receive's cancel.
Everything else keeps the refusal-only behaviour of `returns.rs` (404, canceled order or return,
no active change) and goes to Medusa past it.

Left to Medusa, and why:
- `POST /admin/returns` and `POST /:id/receive`: the answer's `order` is `retrieveOrder(order_id)`
  with no config (every column, items, shipping methods, totals, the active change): not ported.
- `POST /:id/request` (confirm): `confirmOrderChanges` writes the order's new version (items,
  shipping, summary), creates the return items, and runs
  `createOrUpdateOrderPaymentCollectionWorkflow` (a payment collection for the refund).
- `POST /:id/receive/confirm`: `500` after writing in the lab (see `admin-returns.md`).
- `POST /:id/cancel`: a confirmed `CANCEL_RETURN_ITEM` change and a new version.
- The shipping method routes: `SHIPPING_ADD` creates an `order_shipping_method` priced from the
  option, and the preview reads added methods again with their tax lines.

## `/admin/workflows-executions` writes

Body schema `AdminCreateWorkflowsAsyncResponse` (`transaction_id`, `step_id` required strings,
`response`, `compensate_input`, `action` lower-cased then `invoke` | `compensate`), strict. Lab
messages: `Invalid request: Field 'transaction_id' is required; Field 'step_id' is required`,
`Invalid request: Expected: 'invoke, compensate' for field 'action', but got: 'bogus'` (the value as sent, not lower-cased: `'Retry'`),
`Invalid request: Unrecognized fields: 'x'`, `Invalid request: Expected type: 'string' for field
'transaction_id', got: '5'`.

A valid body fails every time with `500 unknown_error`, writing nothing: `setStepSuccess` /
`setStepFailure` throw `Workflow with id "<id>" not found.` for an unregistered workflow, and
for a registered one `exportedWorkflow.registerStepSuccess({ container: req.scope })` builds a
`LocalWorkflow` whose `resolveContainer` calls `createMedusaContainer({}, req.scope)` →
`req.scope.createScope()`, which throws `TypeError: parentContainer?.createScope is not a
function` before the transaction is looked up. Ported: those 500s and the two 400 messages
above (one kind of error at a time). Left to Medusa: other validator errors (their combined
order not checked), `POST /:workflow_id/run` (its `404 Workflow with id "<id>" not found.`
depends on the workflows a deployment registers; a run executes the workflow), and the
`subscribe` streams (server-sent events).
