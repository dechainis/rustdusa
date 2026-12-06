# Draft orders (admin)

How Medusa 2.23.1 answers `/admin/draft-orders` and what rustdusa ports. Ported in
`rust/app/src/admin/draft_orders.rs` on the order reader of `store/orders.rs` (see
[orders.md](orders.md)); checked by the recorded cases `zzzzzzz-draft-orders`,
`scenarios/draft-orders.json`, and a lab Medusa over a copy of the fixture (the same 17 requests
against Medusa alone and against rustdusa in front of it: answers, rows and events identical with
ids and dates masked).

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/draft-orders/` (`route.js`, `[id]/route.js`, `query-config.js`,
  `validators.js`, `middlewares.js`, `[id]/convert-to-order/route.js`, the `edit/` routes)
- `core-flows/dist/order/workflows/get-orders-list.js`, `get-order-detail.js`, `create-order.js`
- `core-flows/dist/draft-order/workflows/` (`delete-draft-order.js`, `convert-draft-order.js`,
  `update-draft-order.js`) and `draft-order/steps/delete-draft-order.js`
- `order/dist/services/order-module-service.js` (`deleteOrders`),
  `utils/dist/modules-sdk/medusa-internal-service.js` (`delete`: events from `RETURNING`)

## A draft order

An `order` row with `is_draft_order = true` and status `draft`, created by
`POST /admin/draft-orders` through `createOrderWorkflow` (customer found or created by email,
prices, inventory check, tax lines, adjustments). It has `version` 1, one summary row, its items
(`order_item` + `order_line_item`) and its addresses. `convert-to-order` sets status `pending` and
`is_draft_order = false` after recomputing tax lines and reserving inventory.

## Reads

- `GET /admin/draft-orders`: `getOrdersListWorkflow` with `is_draft_order: true`. Default fields
  `id, display_id, custom_display_id, status, version, email, region_id, *items, summary, total,
  metadata, created_at, updated_at`; the workflow adds `id, status, version, items.*` and the
  status fields, and keeps `items` because a requested field names them. `limit` defaults to 50
  (`createFindParams({ limit: 50 })`), not the query config's 20.
- With `total` asked for, `*items` gives the module's formatted items in full (line item, order
  item quantities merged in, `tax_lines`, `adjustments`, `detail`, the item totals and their raw
  twins), without a variant: the same items as the detail's, minus `variant`.
- `GET /admin/draft-orders/:id`: `getOrderDetailWorkflow` filtered `is_draft_order: true`, so an
  order that is not a draft is a 404. The validator is `createSelectParams()`: `?version=1` is a
  400 (`Unrecognized fields: 'version'`), although the route passes `validatedQuery.version`.
  Default relations: `*items` with `tax_lines`, `adjustments`, `detail`, `variant`,
  `variant.product`; both addresses; `*shipping_methods` with `tax_lines`, `adjustments`.
- An address that is not there is left out of the answer (no key at all), as the empty draft
  shows: `*shipping_address` without `shipping_address_id` selected. The shared reader now does
  the same (it declined before); no order field list here can select the `_id` columns.

## Delete

`deleteDraftOrdersWorkflow`: `useQueryGraphStep` on the order (`throwIfKeyNotFound`: an unknown or
deleted id is a 404), a check that it is a draft (status `draft` and `is_draft_order`; otherwise
`One or more orders are not draft`), `removeRemoteLinkStep({ order: { order_id } })` (soft deletes
the order's links: cart, payment collections, promotions, fulfillments), then the order module's
`deleteOrders`:

1. hard deletes the order's addresses and order changes (`order.order-address.deleted` per row),
2. hard deletes the order (`order.order.deleted`); Postgres cascades to `order_item`,
   `order_summary`, `order_shipping`, `order_transaction`, `order_credit_line`, `order_change`
   with no event,
3. hard deletes the line items and shipping methods (`order.order-line-item.deleted` per row;
   their tax lines and adjustments cascade).

Every event is a module event (`source` `order`, `object` the model in snake case), grouped,
in the order of each `DELETE ... RETURNING`. The answer is
`{ "id", "object": "draft-order", "deleted": true }`. Seen on the lab: a draft with two items
and two addresses publishes two address events, the order's, and two line item events; the
customer `createOrderWorkflow` made stays.

rustdusa answers the delete only when the draft has nothing but items, addresses and its summary:
no shipping method, order change (an update of the draft registers one), transaction, credit
line, tax line, adjustment, return, claim, exchange or link row, and no line item shared with
another order.

## Left to Medusa

Creating (`createOrderWorkflow`: pricing, inventory, tax lines, customers), updating (registers
order changes), converting (tax lines, reservations, `order.placed`), every `/edit` route (order
changes), list filters, `q`, `order`, list rows with items but no totals, unknown or non-draft
ids, any other credential.

**Not verified:** items stored in an order other than their id order (the shared reader declines
them; Medusa reads them with no ORDER BY).
