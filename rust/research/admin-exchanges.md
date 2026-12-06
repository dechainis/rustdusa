# Admin exchanges

How Medusa 2.23.1 answers the 18 routes of `/admin/exchanges`, and what rustdusa ports. Ported in
`rust/app/src/admin/exchanges.rs`; checked by the recorded cases `zzzzzzzz-exchanges` and the
scenario `scenarios/admin-exchanges.json` (an order made by checkout, fulfilled, then an exchange
begun, given an outbound item and a returned item, confirmed, canceled, and a second exchange begun
and its request canceled).

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/exchanges/` (`route.js`, `[id]/**/route.js`, `middlewares.js`,
  `validators.js`, `query-config.js`)
- `core-flows/dist/order/workflows/exchange/*.js` (one workflow per route, below),
  `order/utils/order-validation.js`, `order/steps/exchange/delete-exchanges.js`
- `order/dist/models/exchange.js`, `exchange-item.js`, `order/dist/utils/transform-order.js`
  (`formatOrder`, `formatExchange`), `order/dist/utils/base-repository-find.js`,
  `order/dist/joiner-config.js` (the entity name `OrderExchange` of the 404s)
- `query/dist/joiner/execute.js` (`checkIfKeysExist`: `<entity> <pk> not found: <ids>`)
- Lab runs of the reference Medusa on a copy of the fixture (answers, rows and events).

## Routes and workflows

| Route | Workflow | Answer |
| --- | --- | --- |
| `GET /admin/exchanges` | `remoteQuery` `order_exchanges` | `{ exchanges, count, offset, limit }` |
| `GET /admin/exchanges/:id` | `refetchEntity` `order_exchange` | `{ exchange }`, `404 Exchange with id: <id> was not found` |
| `POST /admin/exchanges` | `beginExchangeOrderWorkflow` | `{ order: retrieveOrder(order_id), exchange }` |
| `POST /:id/cancel` | `cancelOrderExchangeWorkflow` | `{ exchange: undefined }` = `{}` |
| `POST /:id/request` | `confirmExchangeRequestWorkflow` | `{ order_preview, exchange, return }` |
| `DELETE /:id/request` | `cancelBeginOrderExchangeWorkflow` | `{ id, object: "exchange", deleted: true }` |
| `POST /:id/inbound/items` | route read + `orderExchangeRequestItemReturnWorkflow` | `{ order_preview, return }` |
| `POST /:id/inbound/items/:action_id` | route read + `updateRequestItemReturnWorkflow` | same |
| `DELETE /:id/inbound/items/:action_id` | `refetchEntity` + `removeItemReturnActionWorkflow` | same |
| `POST /:id/inbound/shipping-method` | route read + `createExchangeShippingMethodWorkflow` | same |
| `POST /:id/inbound/shipping-method/:action_id` | route read + `updateReturnShippingMethodWorkflow` | `{ order_preview, exchange }` |
| `DELETE /:id/inbound/shipping-method/:action_id` | route read + `removeReturnShippingMethodWorkflow` | `{ order_preview, return }` |
| `POST /:id/outbound/items` | `orderExchangeAddNewItemWorkflow` | `{ order_preview, exchange }` |
| `POST /:id/outbound/items/:action_id` | `updateExchangeAddItemWorkflow` | same |
| `DELETE /:id/outbound/items/:action_id` | `removeItemExchangeActionWorkflow` | same |
| `POST /:id/outbound/shipping-method` | `createExchangeShippingMethodWorkflow` | same |
| `POST /:id/outbound/shipping-method/:action_id` | `updateExchangeShippingMethodWorkflow` | same |
| `DELETE /:id/outbound/shipping-method/:action_id` | `removeExchangeShippingMethodWorkflow` | same |

There is no `POST` or `DELETE /admin/exchanges/:id` route (the middleware for the `DELETE` has no
handler behind it). `POST /:id/request` validates no body (only the query): Medusa ignores the
object it gets. The other bodies are zod schemas with a strict top level.

## Reads

`defaultAdminExchangeFields`: `id, order_id, return_id, display_id, order_version, created_by,
created_at, updated_at, canceled_at`; the retrieve adds `additional_items.*`. `order_id` and
`return_id` are `persist: false` keys of one-to-one relations: `return_id` is left out when null
(lab). `fields=*` answers the same keys as the defaults (lab), so it is declined like the returns'.

- The retrieve (`listOrderExchanges` through the order module's `find`) populates `order` and
  `order.items` (the current version) and `formatExchange` sets each additional item's `detail` to
  the order item's `detail` (`formatOrder`'s `order_item` row). An additional item reads `id, note,
  metadata, exchange_id, item_id, raw_quantity, created_at, updated_at, deleted_at, item: { id },
  quantity, detail` (lab): `item` after `deleted_at`, as for return items.
- The list (`findAndCount`, select-in) has no order items: no `detail`.
- Additional items are read with no `ORDER BY`: an exchange with more than one goes to Medusa.
- Ordered by id, `limit` 15 (the validator's `createFindParams` wins over the config's 20).

## Writes: the refusals before any write

Every `:id` workflow starts with `useRemoteQueryStep({ entry_point: "order_exchange",
throw_if_key_not_found: true })`; the inbound routes read the exchange themselves first with
`throwIfKeyNotFound`. Both answer `404 {"type":"not_found","message":"OrderExchange id not found:
<id>"}`. The exception is `DELETE /:id/inbound/items/:action_id`, whose route uses `refetchEntity`
(no throw) and then reads `exchange.return_id` of `undefined`: a `TypeError`, `500 unknown_error`
for a missing or deleted exchange (recorded, ported).

`beginExchangeOrderWorkflow` reads the order (`404 Order id not found: <id>`), then
`throwIfOrderIsCancelled` (`status === "canceled"` → `400 Order with id <id> has been canceled.`).
An order with a change in progress is refused by `createOrderChangeStep` after the exchange was
inserted (its `display_id` is spent): left to Medusa.

The checks, in each workflow's order (all reads before them, no write):

| Workflow | Checks |
| --- | --- |
| confirm request, cancel request, outbound items, outbound item update/remove | order canceled, exchange canceled, no active change |
| inbound items (exchange with a return) | order, exchange, return canceled, no active change |
| outbound shipping update/remove | exchange canceled, no active change (no order read) |
| cancel | exchange canceled (after reading the return, no throw) |

The active change is `order_change` filtered by `order_id`, `exchange_id`, `status` in
`pending`/`requested`, `list: false`. `400 An active Order Change is required to proceed` when
there is none; several, or one with `confirmed_at`/`declined_at`/`canceled_at`, go to Medusa.

Then the `:action_id` lookup among the change's actions:
- `updateExchangeAddItemWorkflow`: `400 invalid_data No request to add item for exchange <id> in
  order change <change>` (missing) and `Action <id> is not adding an item` (another action).
- `removeItemExchangeActionWorkflow`, `removeExchangeShippingMethodWorkflow`,
  `updateExchangeShippingMethodWorkflow`: a plain `throw new Error(...)`, which Medusa's error
  handler answers `500 {"code":"unknown_error","type":"unknown_error","message":"An unknown error
  occurred."}` (lab, missing and wrong-type actions).
- `updateExchangeShippingMethodWorkflow` with `custom_amount: null` first reads the shipping method
  of the action and its option (a `TypeError` for a missing action): only the 404 then.

Not ported, because Medusa writes before its checks or fails in a way not studied:
- Inbound items of an exchange with no return: `createReturnsStep` and `updateOrderChangesStep`
  run before the validation.
- Both `shipping-method` creations: `fetchShippingOptionForOrderWorkflow` runs before the checks,
  and `orderChange.actions` of a missing change is a `TypeError`.
- The inbound `:action_id` routes past the 404 (the return's workflows with the exchange's
  `return_id`).

## `DELETE /admin/exchanges/:id/request`

`cancelBeginOrderExchangeWorkflow`: the reads and checks above, then in parallel
`deleteReturnsStep([exchange.return_id])`, `deleteExchangesStep([id])`,
`deleteOrderChangesStep([change])`, `deleteOrderShippingMethods(<SHIPPING_ADD reference ids>)`.
For an exchange just begun (`return_id` null), `deleteReturnsStep` gets `[undefined]` and does
nothing (no row, no event). Soft deletes: the exchange (`deleted_at`, `updated_at`; cascades to
`additional_items`, `transactions`) and the change (cascades to `actions`). Events (lab):
`order.order-change.deleted`, `order.order-exchange.deleted`.

Ported for an exchange with no return, no additional item, shipping row or transaction, and an
active change with no action at all. Anything else goes to Medusa.

## Left to Medusa

- `POST /admin/exchanges` success: `retrieveOrder(order_id)` with every column, the default
  relations and totals (as for returns), with the exchange.
- Every `order_preview` answer (the order change engine with `ITEM_ADD`, `RETURN_ITEM`,
  `SHIPPING_ADD` actions), the confirmation (exchange items, return items, reservations, a payment
  collection, `order.exchange_created`), the cancellation (`cancelOrderExchangeStep`, the
  reservations of the additional items, `cancelReturnWorkflow`).
