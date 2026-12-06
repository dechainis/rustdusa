# Order changes: the shared core

How Medusa 2.23.1's order module keeps order changes and previews an order with its active change
applied, and the API of `rust/app/src/order_changes.rs`, the module every change-based flow shares
(order edits now; claims, exchanges and returns next). Checked by `scenarios/order-edits.json`
(answers, rows and events against a plain Medusa) and the recorded cases `zzzzzzz-order-edits`.

Sources (under `node_modules/@medusajs/`):
- `order/dist/services/order-module-service.js`: `createOrderChange_`, `previewOrderChange`,
  `includeTaxLinesAndAdjustmentsToPreview`, `retrieveOrder`, `getActiveOrderChange_`,
  `getAndValidateOrderChange_`, `addOrderAction_`
- `order/dist/utils/calculate-order-change.js` (`OrderChangeProcessing`, `getSummaryFromOrder`),
  `apply-order-changes.js`, `set-action-reference.js`, `actions/item-update.js`
- `order/dist/models/order-change.js`, `order-change-action.js`
- `core-flows/dist/order/steps/create-order-change.js`, `delete-order-changes.js`,
  `update-order-changes.js`, `preview-order-change.js`; `workflows/create-order-change-actions.js`,
  `compute-adjustments-for-preview.js`, `update-order-change.js`
- Lab runs of the reference Medusa on a copy of the fixture (answers and events of every step of
  the scenario).

## The rows

- `order_change`: `version` is the order's version plus one (`createOrderChange_` reads the
  order's `version`), `status` `pending`, `change_type` (`edit`, `return_request`, `claim`,
  `exchange`...). An order has at most one *active* change (`pending` or `requested`, not
  deleted): `createOrderChange_` refuses a second with `400 Order (<id>) already has an existing
  active order change`. Soft deletion sets `deleted_at` only and cascades to the actions
  (`cascades({ delete: ["actions"] })`).
- `order_change_action`: `ordering` comes from a sequence (`model.autoincrement()`), `order_id` and
  `version` from the change (`addOrderAction_` overwrites them), `details` is `jsonb` (Postgres
  orders its keys), `amount` stays `NULL` until the change is confirmed: the preview computes it in
  memory.
- Module events: `order.order-change.created|updated|deleted`, `order.order-change-action.created`
  (`source: "order"`, `object` in snake case), in the workflow's group.

## Three serializations of a change

| Where | Keys |
|---|---|
| `createOrderChange` answer (`POST /admin/order-edits`) | every column in definition order (`id`, `return_id`, `claim_id`, `exchange_id`, `version`, `change_type`, `description`, `status`, `internal_note`, `created_by`, `requested_by`, `requested_at`, `confirmed_*`, `declined_*`, `metadata`, `declined_at`, `canceled_*`, `carry_over_promotions`, `no_notification`, `order_id`, `created_at`, `updated_at`, `deleted_at`), then `actions` |
| `query.graph` with `admin/order-changes` defaults | the config's field order (`id`, `order_id`, `return_id`, ..., `created_at`, `updated_at`, `carry_over_promotions`), then `actions` (`*actions`, every action column) |
| The preview's `order_change` | `getActiveOrderChange_`'s select in definition order (`id`, `return_id`, `claim_id`, `exchange_id`, `version`, `change_type`, `description`, `status`, `internal_note`, `requested_by`, `requested_at`, `carry_over_promotions`, `no_notification`, `order_id`), then `order`: the order entity the module loaded, **before** `formatOrder` |

An action: `id`, `order_id`, `return_id`, `claim_id`, `exchange_id`, `ordering`, `version`,
`reference`, `reference_id`, `action`, `details`, `internal_note`, `applied`, `order_change_id`,
`raw_amount`, `created_at`, `updated_at`, `deleted_at`, `amount` (the getter last). A workflow's
`actions.*` query (the `order-edit.requested` event's data) writes them the same way, in physical
order (no `ORDER BY`).

## `previewOrderChange`

1. `retrieveOrder(id, { select: id, version, items.detail, summary, total, email; relations:
   transactions, credit_lines })`: the totals relations are added (`addRelationsToCalculateTotals`),
   the active change is set as `order.order_change` **before** `formatOrder`, so in the answer it
   sits after `credit_lines` and before the totals. Its `order` is the loaded entity: `summary` as
   rows (`id`, `totals` as stored jsonb), `items` as `order_item` rows with `item` (the line item,
   with `tax_lines` and `adjustments`) after `order_id`, `shipping_methods` as `order_shipping`
   rows with `return`, `exchange`, `claim` (`null`) after their keys and `shipping_method` before
   `created_at`, `transactions`, `credit_lines`.
2. With no active change, the formatted order is the answer (`crate::store::orders::preview`).
3. Otherwise the change's actions, sorted by `ordering`, go through `applyChangesToOrder` with
   `addActionReferenceToObject`: `calculateOrderChange` works on a JSON copy of the formatted
   order; each action type's `validate` and `operation` run; every action that touched an item is
   appended to that item's `actions` (after the item's totals), with `amount` set to what the
   operation returned (`raw_amount` beside it).
4. `includeTaxLinesAndAdjustmentsToPreview`: items whose `id` is not their `detail.item_id` (added
   items) are read again with tax lines and adjustments; shipping methods without
   `shipping_option_id` likewise. Nothing for existing items.
5. `decorateCartTotals` on the result, then `summary = getSummaryFromOrder(order)`:
   `transaction_total`, `original_order_total` (the order's total **before** the actions),
   `current_order_total` (the new total), `pending_difference` (total minus transactions),
   `paid_total`, `refunded_total`, `credit_line_total` (credit lines without an id),
   `accounting_total` (the new total), then their `raw_` twins. The stored summary's
   `pending_difference` recomputation of `formatOrder` is replaced.

`ITEM_UPDATE` (`actions/item-update.js`): `validate` needs `details.reference_id` naming an item
(`400 Item ID "<id>" not found.`), a `quantity`, and no quantity below `detail.fulfilled_quantity`.
`operation`: the item's and its detail's `quantity` become the action's; with a `unit_price` the
amount is `new price × new quantity − old price × old quantity`, else `unit_price × (new − old)`,
where "old" is the quantity after the previous actions (two updates of one item: `+1` then `−2`
times the price). Metadata is merged (`mergeMetadata`) or cleared with `null`.

## The Rust API (`crate::order_changes`)

- `active_changes(db, order_id)`, `active(db, order_id)` (exactly one, else `None`), `find(db, id)`:
  `Change { id, order_id, version, change_type, carry_over_promotions, row }`, `row` the stored
  row as `to_jsonb`.
- `actions(db, change_id)`: the live actions in `ordering`; `None` when Postgres stores them in
  another order (the module reads them with no `ORDER BY`).
- `serialize_full`, `serialize_graph`, `serialize_action`, `actions_for_event`: the
  serializations above (an action with an amount declines: its getter is not ported).
- `create(tx, &NewChange, at)`, `add_action(tx, &NewAction, at)`, `soft_delete(tx, id, at)`: the
  writes; the caller checks the order and the active change first and publishes the events with a
  `Group` (`module(...)`, `workflow(name, data)`).
- `preview(db, order_id)`: `previewOrderChange` for an order with an active `edit` change holding
  only `ITEM_UPDATE` actions whose details are exactly `reference_id`, `quantity` (whole, from 1)
  and `quantity_diff`, no `carry_over_promotions`, no promotion on the order, and an order
  `crate::store::orders` reads (no tax line, adjustment, credit line, transaction; items and
  shipping methods in id order). `previewable(db, order_id)`: the same check, for a route that
  must know before it writes.
- `order_state(db, order_id)`: `status`, `canceled_at`, `version`.

`crate::store::orders::raw_order` gives the order entity before `formatOrder` (what a change embeds);
`load` formats it. `GET /admin/orders/:id/preview` uses `preview` when the order has an active
change.

## For the next units (claims, exchanges, returns)

- A claim or exchange change is `change_type` `claim` / `exchange` with `claim_id` /
  `exchange_id` on the change and its actions; `preview` declines them today (`change_type` must
  be `edit`). Their actions (`ITEM_ADD` with new line items, `RETURN_ITEM`, `SHIPPING_ADD`,
  `ITEM_REMOVE`) each need their `operation` from `order/dist/utils/actions/` and the
  `includeTaxLinesAndAdjustmentsToPreview` branch for added items and methods (the new line item
  read again with its tax lines; its `detail` is the upsert row merged with the item).
- `computeAdjustmentsForPreviewWorkflow` writes `ITEM_ADJUSTMENTS_REPLACE` /
  `SHIPPING_ADJUSTMENTS_REPLACE` actions when the order has promotions and the change carries them
  over, and deletes them otherwise: with no promotion and no carry-over it writes nothing.
- Confirming (`confirmOrderChange` → `applyOrderChanges_`) writes the new version (order items,
  shipping rows, summary, the order's `version`), marks the actions `applied` with their amounts,
  and the order edit's confirmation also replaces reservations and payment collections: not
  ported.
