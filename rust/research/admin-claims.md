# Admin claims

How Medusa 2.23.1 answers the 21 routes of `/admin/claims`, and what rustdusa ports. Ported in
`rust/app/src/admin/claims.rs` on the shared guard of `rust/app/src/order_changes.rs` (`guard`,
`owned_active_changes`, `action_kind`); checked by the recorded cases `zzzzzzzz-claims` and the
scenario `scenarios/admin-claims.json` (an order made by checkout, fulfilled, then claims begun,
given items, canceled, confirmed and canceled again).

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/claims/` (`route.js`, `[id]/**/route.js`, `middlewares.js`,
  `validators.js`, `query-config.js`)
- `core-flows/dist/order/workflows/claim/*.js` (one workflow per route), the return workflows the
  inbound action routes call, `order/utils/order-validation.js`, `order/steps/claim/*`
- `order/dist/models/claim.js`, `claim-item.js`, `order/dist/utils/transform-order.js`
  (`formatClaim`), `order/dist/utils/base-repository-find.js`, `order/dist/joiner-config.js`
- `query/dist/joiner/execute.js` (the `throwIfKeyNotFound` message: `<entity> id not found`, the
  entity being `OrderClaim`)
- Lab runs of the reference Medusa on a copy of the fixture (answers, rows and events).

## Routes and workflows

| Route | Workflow | Answer |
| --- | --- | --- |
| `GET /admin/claims` | `remoteQuery` `order_claims` | `{ claims, count, offset, limit }` |
| `POST /admin/claims` | `beginClaimOrderWorkflow` | `{ order: retrieveOrder, claim }` |
| `GET /admin/claims/:id` | `refetchEntity` `order_claim` | `{ claim }` |
| `POST /:id/cancel` | `cancelOrderClaimWorkflow` | `{ claim: undefined }` = `{}` |
| `POST /:id/request` | `confirmClaimRequestWorkflow` | `{ order_preview, claim, return }` |
| `DELETE /:id/request` | `cancelBeginOrderClaimWorkflow` | `{ id, object: "claim", deleted: true }` |
| `POST /:id/claim-items` | `orderClaimItemWorkflow` (`WRITE_OFF_ITEM`) | `{ order_preview, claim }` |
| `POST /:id/claim-items/:action_id` | `updateClaimItemWorkflow` | same |
| `DELETE /:id/claim-items/:action_id` | `removeItemClaimActionWorkflow` | same |
| `POST /:id/inbound/items` | `orderClaimRequestItemReturnWorkflow` (`RETURN_ITEM`) | `{ order_preview, return }` |
| `POST /:id/inbound/items/:action_id` | `updateRequestItemReturnWorkflow` | same |
| `DELETE /:id/inbound/items/:action_id` | `removeItemReturnActionWorkflow` | same |
| `POST /:id/inbound/shipping-method` | `createClaimShippingMethodWorkflow` (return) | same |
| `POST /:id/inbound/shipping-method/:action_id` | `updateReturnShippingMethodWorkflow` | `{ order_preview, claim }` |
| `DELETE /:id/inbound/shipping-method/:action_id` | `removeClaimShippingMethodWorkflow` | `{ order_preview, return }` |
| `POST /:id/outbound/items` | `orderClaimAddNewItemWorkflow` (`ITEM_ADD`) | `{ order_preview, claim }` |
| `POST /:id/outbound/items/:action_id` | `updateClaimAddItemWorkflow` | same |
| `DELETE /:id/outbound/items/:action_id` | `removeAddItemClaimActionWorkflow` | same |
| `POST /:id/outbound/shipping-method` | `createClaimShippingMethodWorkflow` | same |
| `POST /:id/outbound/shipping-method/:action_id` | `updateClaimShippingMethodWorkflow` | same |
| `DELETE /:id/outbound/shipping-method/:action_id` | `removeClaimShippingMethodWorkflow` | same |

Middlewares: `authorize(...)` (a no-op without the RBAC module), the bodies' zod schemas (top
level strict; nested objects strip unknown keys, which rustdusa declines), `validateAndTransformQuery`
on the GETs and most writes. `POST /:id/request` validates **no body**; the DELETE routes of
`:action_id` validate `fields` only; `DELETE /:id/request` validates nothing.

## Reads

`defaultAdminClaimFields`: `id, type, order_id, return_id, display_id, order_version,
refund_amount, created_by, created_at, updated_at, canceled_at`; the retrieve adds
`additional_items.*`, `claim_items.*`, `claim_items.reason.*` (`reason` is an enum column of the
claim item, not a relation: Medusa answers the column).

- `return_id` is the key of a one-to-one relation (`persist: false`): left out when null.
- The list limit defaults to 15 (`createFindParams`), ordered by id.
- The retrieve's 404 is the route's own: `Claim with id: <id> was not found`.
- `additional_items` and `claim_items` are both `hasMany(OrderClaimItem, mappedBy: "claim")`:
  the same rows, which `formatClaim` filters by `is_additional_item`, each given `detail`, the
  order item of the order's current version for its line item (the list loads the order without
  items: no `detail`). Lists come in the order of the field list. A claim item under `*`: `id,
  reason, is_additional_item, note, metadata, claim_id, item_id, raw_quantity, created_at,
  updated_at, deleted_at, item: { id }, quantity, detail`.

Ported: the list with fields among the default columns; the retrieve with those and
`*additional_items` / `*claim_items` (with `claim_items.reason.*`), for claims whose lists hold at
most one item each (the ORM reads them with no `ORDER BY`) and whose items have exactly one order
item in the current version. A refund amount, an order that is gone, filters, `*`, `order.*`,
explicit item fields go to Medusa.

## Writes: what is answered

- `POST /admin/claims`: `404 Order id not found: <id>`. **Medusa quirk kept:** its validation
  step calls `throwIfIsCancelled(order)` on an order read with `fields: ["id", "status"]`, so
  `canceled_at` is never there and a claim is begun on a canceled order (lab). A change in
  progress is refused only after the claim was written (its `display_id` spent): left to Medusa.
- Every `:id` route: `404 OrderClaim id not found: <id>` (the workflow's or the route's own
  query), except `DELETE /:id/inbound/items/:action_id`, whose route reads the claim with
  `refetchEntity` and then `claim.return_id`: a missing claim is a `TypeError`, `500
  unknown_error`.
- The validation steps (`throwIfIsCancelled(order)`, `throwIfIsCancelled(claim, "Claim")`,
  `throwIfOrderChangeIsNotActive`): claim items, outbound items, confirm. Inbound items only on a
  claim that already has its return (without one the workflow creates the return before it
  validates); there the return's `canceled_at` is checked after the claim's.
- Shipping methods (`POST /:id/{in,out}bound/shipping-method`): with no active change the input of
  `fetchShippingOptionForOrderWorkflow` reads `orderChange.actions` before any validation: `500
  unknown_error` whatever else is canceled (lab).
- Action routes, after the guard: the action must be a live action of the change with the right
  type. `updateClaimAddItemWorkflow` answers `400 No request to add item for claim <claim> in
  order change <change>` / `400 Action <id> is not adding an item`; the others throw a plain
  `Error` (500). `updateClaimShippingMethodWorkflow` and `removeClaimShippingMethodWorkflow` check
  the claim and the change, not the order; a `custom_amount: null` reads the action before the
  validation (left to Medusa).
- `POST /:id/cancel`: `400 Claim with id <id> has been canceled.` for a canceled claim whose
  return is there (the return is read first; a claim without one is read with no id: not
  ported). Canceling a claim with a pending change answers `400 Order (<id>) already has an
  existing active order change` (lab): left to Medusa.
- `DELETE /:id/request` in full: soft deletes of the claim, its change and the change's actions
  (`deleted_at`, `updated_at`), events `order.order-claim.deleted`, `order.order-change.deleted`,
  one `order.order-change-action.deleted` per action, for a claim with no return, no items,
  shipping rows or transactions, whose change has no `SHIPPING_ADD` and no deleted action.
  `deleteReturnsStep([undefined])` deletes nothing.

## Left to Medusa

Every answer with an `order_preview` (claim items, inbound and outbound items and shipping
methods, the action routes past their refusals, confirming), `POST /admin/claims` success (an
`order` with totals), canceling a claim (a confirmed order change, the return's cancel,
reservations), canceling a request with a return or shipping methods.
