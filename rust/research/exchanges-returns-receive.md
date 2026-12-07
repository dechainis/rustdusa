# Receiving returns, exchange and return lists, batch 9

What Medusa 2.23.1 does when a return is received (`POST /admin/returns/:id/receive`, its items,
`POST /admin/returns/:id/receive/confirm`), what the lists and retrieves of `/admin/exchanges` and
`/admin/returns` answer past their readers, and why confirming an exchange is still Medusa's.
Ported in `rust/app/src/admin/return_receive.rs` and `rust/app/src/admin/change_lists.rs`; checked
by `scenarios/admin-exchange-confirm.json` (an order made by checkout and fulfilled, a return at
the stock location with two items requested and confirmed, a receive begun, one item received
and confirmed, a second receive with the other item dismissed and confirmed, then an exchange
with one item in, one variant out, confirmed and canceled) and the recorded cases
`zzzzzzzzzzz-exchanges`.

Sources (under `node_modules/@medusajs/`): `core-flows/dist/order/workflows/return/
begin-receive-return.js`, `confirm-receive-return-request.js`,
`order/workflows/create-or-update-order-payment-collection.js`,
`inventory/steps/adjust-inventory-levels.js`, `order/workflows/exchange/*.js`,
`order/workflows/add-line-items.js`, `order/dist/services/order-module-service.js`
(`createOrderChange_`, `previewOrderChange`, `applyOrderChanges_`),
`order/dist/utils/apply-order-changes.js`, `order/dist/utils/calculate-order-change.js`
(`getSummaryFromOrder`), `inventory/dist/services/inventory-module.js` (`adjustInventory_`),
`medusa/dist/api/admin/{returns,exchanges}/**`; lab runs of the reference Medusa (answers, rows
and events of every step of the scenario).

## `POST /admin/returns/:id/receive` (`beginReceiveReturnWorkflow`)

The return (`404 Return id not found`), its order; `throwIfIsCancelled` on the order then the
return (no change check); `createOrderChangeStep`: `createOrderChange_` refuses an order with an
active change (`400 invalid_data Order (<id>) already has an existing active order change`)
before it writes, else one `order_change`: `change_type` `return_receive`, `return_id`, the
order's version plus one, `pending`, `description` and `internal_note` from the body. The route
passes no `created_by` (the column stays `null`) and the body's `metadata` is validated and not
used. Event: `order.order-change.created`. Answer `{ order: retrieveOrder(order_id), return }`,
the order with its active change (`order: { id }`), the return with the retrieve defaults.

## `POST /admin/returns/:id/receive/confirm` (`confirmReturnReceiveWorkflow`)

Reads the return (with its items, variants, inventory items and levels), the order, the return's
active change and its actions; validation as the other change workflows. Then, in parallel:

- `updateReturnItemsStep`: per item named by a `RECEIVE_RETURN_ITEM` or
  `RECEIVE_DAMAGED_RETURN_ITEM` action, `received_quantity` = this change's received + dismissed
  quantities and `damaged_quantity` = this change's dismissed ones. **Quirk kept:** the figures are
  set, not added to the stored ones: a second receive overwrites the first (lab: received 1, then
  1 dismissed → `received_quantity` 1, `damaged_quantity` 1).
- `updateReturnsStep`: `received` with `received_at` when every return item's received quantity
  (this change's, else the stored one) equals its quantity, else `partially_received`. Because of
  the quirk above, a return received in two steps stays `partially_received`. A status the return
  already has changes nothing: no `updated_at`, no `order.return.updated` (lab).
- `confirmOrderChanges`: the change `confirmed` (`confirmed_by` the user), its actions applied,
  the new version (items with `return_requested` lowered and `return_received`, or
  `return_dismissed` and `written_off`, raised; shipping rows copied; the summary of
  `getSummaryFromOrder` with `pending_difference` = the new total; the order's `version`).
  **Quirk kept:** `applyOrderChanges_` loads the order with its summary entity, and
  `decorateCartTotals` rewrites that entity's `pending_difference` in memory (total less requested
  returns less transactions); the unit of work flushes it, so the summary row of the version that
  was current gets that value written back, with `order.order-summary.updated` (lab: the v3
  summary 40 → 20 when the next change was confirmed). Nothing is written when it is unchanged.
- `adjustInventoryLevelsStep`: per variant, the received (not dismissed) quantity times the
  inventory item's `required_quantity` added to `stocked_quantity` at the return's `location_id`;
  `inventory.inventory-level.updated` and the workflow's `inventory-level.updated`
  (`{ id, order_id }`). `prepareInventoryUpdate` throws a plain `Error` (500) when a managed
  variant has no level at that location: a return begun without a location fails after other
  parallel steps wrote (the lab 500 noted in `admin-returns.md`).
- `createOrUpdateOrderPaymentCollectionWorkflow` and `order.return_received`. With the
  collection the return request left (`not_paid`, the pending amount), an unchanged pending
  amount updates nothing and publishes nothing (lab).

The answer is `{ order_preview, return }`, the preview read **after** the confirmation: the order
has no active change, so `previewOrderChange` returns `retrieveOrder` as it is (the summary row
with `pending_difference` worked out again).

### What rustdusa answers

A request with no query string for a return of its own (no claim, exchange or refund amount)
with a location, whose order has exactly one active change, the return's `return_receive`, holding
only receive actions (whole quantities, details `reference_id` and `quantity`, none removed); an
order the preview builds and whose version `versioned_with` copies; return items with distinct
order items, each figure changing; every return item's variant managed, with one inventory item
(not shared) stocked at the return's location; a payment collection branch that writes nothing.
Everything else goes to the refusals (`404`) and then to Medusa.

## Lists and retrieves

`GET /admin/exchanges` and `GET /admin/returns` validate `AdminGetOrdersParams` (`id`,
`order_id`, `status`, operator maps on dates) and have no `allowed` fields. Ported now: `id`,
`order_id` (and `status` on returns, one value of `return_status_enum`) as filters on the list
the readers already answer; with fields the readers do not take, the empty answer
`{ <key>: [], count: 0, offset, limit }` when nothing matches (it reads no field: recorded with
`fields=*` and an unknown field). The retrieves answer a missing row's 404 whatever plain fields
they name (also relations under `order`, `items`, `additional_items`). Left to Medusa: a status
outside the enum, several values, the exchanges' `status` filter (no such column), date
operators, unknown relations.

## Exchanges: why confirming one is still Medusa's

`confirmExchangeRequestWorkflow` refuses an exchange without at least one inbound
(`RETURN_ITEM`) and one outbound (`ITEM_ADD`) item (`Order exchange request should have at least
1 item inbound and 1 item outbound`, after creating the items), and its answer is the preview
**with** the `ITEM_ADD` actions applied. An outbound item comes from
`orderExchangeAddNewItemWorkflow`, which runs `addOrderLineItemsWorkflow` (variant prices in the
order's pricing context, inventory confirmation, product and variant fields copied onto a new
`order_line_item`, translations), `updateOrderTaxLinesWorkflow`, the `ITEM_ADD` action,
`computeAdjustmentsForPreviewWorkflow` and `refreshExchangeShippingWorkflow`. The preview's added
item is an in-memory object (no raw quantity, a `detail` without raw twins, `exchange_id` on it;
see the lab answer of "send another variant"). None of this is in the order change core yet
(`apply` in `order_changes.rs` takes no `ITEM_ADD`), and the same pieces serve claims' outbound
items, order edits' added items and draft orders: they belong in the core, written once, before
exchange confirmation, its reservations (only with an outbound shipping method) and
`cancelOrderExchangeWorkflow` (a confirmed change cancelling the items, then
`cancelReturnWorkflow`) can be ported.
