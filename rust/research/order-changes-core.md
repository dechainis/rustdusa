# The order change core, batch 7

What `rust/app/src/order_changes.rs` gained in batch 7, on top of
[order-changes.md](order-changes.md). Checked by `scenarios/order-changes-core.json` (an order made by
checkout with one item of quantity 3, fulfilled, then claims, an exchange and returns begun, claim
items written, updated and removed, and every request canceled) against a plain Medusa 2.23.1, and
by the recorded cases `zzzzzzzzz-order-core`.

Sources (under `node_modules/@medusajs/`): `order/dist/services/order-module-service.js`
(`retrieveOrder`, `shouldIncludeTotals`, `createOrderRelatedEntity_`, `createOrderChange_`,
`previewOrderChange`, `getActiveOrderChange_`), `order/dist/utils/calculate-order-change.js`
(`processAction_`: an `operation` that returns nothing gives `action.amount = 0`),
`order/dist/utils/actions/write-off-item.js`, `return-item.js`, `receive-*.js`, `item-update.js`,
`order/dist/utils/transform-order.js` (`formatOrder`), `core-flows/dist/order/workflows/claim/`
(`begin-order-claim.js`, `claim-item.js`, `update-claim-item.js`, `remove-claim-item-action.js`,
`claim-request-item-return.js`), `exchange/begin-order-exchange.js`, `return/begin-return.js`,
`medusa/dist/api/admin/{claims,exchanges,returns}/route.js`; lab runs of the reference Medusa.

## One preview for every change

`preview_with(db, order_id, change, actions)` is `previewOrderChange` for a change of type `edit`,
`return_request`, `return_receive`, `claim` or `exchange`, with the actions given in `ordering`
(Medusa sorts the loaded actions by `ordering`, so the physical order does not matter; `preview`
reads them with `live_actions`). Each action runs its `validate` and `operation` on the order item
row it names, and the order is formatted again (`formatOrder` copies the row into `detail`; the
item's own fields are the line item's plus `quantity` and the prices, so changing the row and
formatting again gives Medusa's item):

| Action | `validate` | `operation` | `amount` |
|---|---|---|---|
| `ITEM_UPDATE` (whole quantity, no price or metadata) | not below `fulfilled_quantity` | `quantity` | price × (new − current) |
| `RETURN_ITEM` | ≤ fulfilled − requested − received − dismissed | `return_requested_quantity` += q | price × q |
| `RECEIVE_RETURN_ITEM` | ≤ requested | received += q, requested −= q | price × q |
| `RECEIVE_DAMAGED_RETURN_ITEM` | ≤ requested | dismissed, written off += q, requested −= q | price × q |
| `WRITE_OFF_ITEM` | ≤ `quantity` − `written_off_quantity` | `written_off_quantity` += q | `0` |

`WRITE_OFF_ITEM`'s operation returns nothing: `processAction_` sets `action.amount = 0`, a plain
number, so `createRawPropertiesFromBigNumber` leaves `raw_amount` as the row's `null` (lab:
`"raw_amount": null, "amount": 0`). The order's total does not change (`write_off_total` does).

The embedded order's summary shows `pending_difference` as `decorateCartTotals` rewrote it on the
shared object (found by the return unit; now for every change type). `previewable` (used by the
order edit routes before they write) still takes only `edit` changes; the return routes keep their
own check that the change is the return's (`return_request` / `return_receive`).

`GET /admin/orders/:id/preview` and the store order reader now answer claims, exchanges and
returns in progress through the same preview.

## `retrieveOrder` with no config

`POST /admin/claims`, `/admin/exchanges` and `/admin/returns` answer `{ order, <owner> }` with
`orderModuleService.retrieveOrder(order_id)`. The lab answer carries the totals (the relations they need are loaded):
every order column in definition order (`id`, `display_id`, `custom_display_id`, `region_id`,
`customer_id`, `version`, `sales_channel_id`, `status`, `is_draft_order`, `email`,
`currency_code`, `locale`, `no_notification`, `metadata`, `canceled_at`, `shipping_address: {id}`,
`billing_address: {id}`, `created_at`, `updated_at`, `deleted_at`, `shipping_address_id`,
`billing_address_id`), the formatted `items`, `shipping_methods`, `credit_lines` (identical to
the preview's), `order_change` (`getActiveOrderChange_`'s select, its `order` the `{ id }`
reference), then the totals in the preview's order. No `summary`, no `transactions`.
`retrieve_order` builds it; declined without both addresses or exactly one active change.

## Beginning a claim, an exchange, a return

`begin` writes the owner row (`order_version` the order's version, `display_id` from its sequence,
`created_by` the user, `metadata`; a claim's `type`; a return's `location_id`, `status` `open`) and
the change (`change_type` `claim` / `exchange` / `return_request`, the owner's key, version plus
one, `created_by` the user, `description`, `internal_note`). Events in one group: the owner's
`created` (`order.order-claim.created`, `order.order-exchange.created`, `order.return.created`),
then `order.order-change.created`. `begin_answered` forwards before writing when the order has an
active change (Medusa refuses only after writing the owner, its `display_id` spent) or the order
is one `retrieve_order` declines. The routes keep their refusals (claims: only the order's 404,
Medusa begins claims on canceled orders; exchanges and returns: the 404 and the canceled order).

## Claim items

`POST /admin/claims/:id/claim-items` writes one `WRITE_OFF_ITEM` per item (`claim_id`, `reference`
`order_claim`, `reference_id` the claim, details `reference_id`, `reason` when given, `quantity`;
the item's `internal_note` on the action), `order.order-change-action.created` each, answer
`{ order_preview, claim }` (the claim with the retrieve defaults). As for returns, `validate` runs
only in the preview after Medusa wrote the row (then compensates, the sequence spent): a body that
would not validate goes to Medusa. `POST /:id/claim-items/:action_id` merges `{ quantity }` into
the details and sets `internal_note` (`order.order-change-action.updated`); `DELETE` soft-deletes
the action (`order.order-change-action.deleted`). Answered when the claim's change is the order's
only active change, not closed, without shipping methods, on an order the preview builds.

## Inbound items of a claim or an exchange without a return

`orderClaimRequestItemReturnWorkflow` / `orderExchangeRequestItemReturnWorkflow` create the return
**before** they validate: `createReturnsStep` (the owner's key, `location_id` the first location
level found under `items.variant.inventory_items.inventory.location_levels` of the first item,
`order_version` the order's, no `created_by`), `updateOrderChangesStep` (the change's `return_id`),
the validation (order, owner, return canceled, active change, items in the order,
`throwIfManagedItemsNotStockedAtReturnLocation`), `updateOrderClaimsStep` /
`updateOrderExchangesStep` (the owner's `return_id`), one `RETURN_ITEM` per item (`claim_id` or
`exchange_id`, `return_id`, `reference` `return`, details `reference_id`, `quantity`), then the
preview. Events (lab): `order.return.created`, `order.order-change.updated`,
`order.order-claim.updated` (or `-exchange-`), `order.order-change-action.created`. The route
answers `{ order_preview, return }`, the return with `defaultAdminDetailsReturnFields` (its
`claim_id` or `exchange_id` at its place, the other left out). `request_inbound` writes all of it
when nothing would fail after writing: items `{ id, quantity, internal_note }` only, every item in
the order, one location level or none for the first item's variant (several are read with no
`ORDER BY`: forwarded), the managed items stocked there, the actions valid, no shipping method on
the change. A body with `metadata`, `reason_id` or `location_id` goes to Medusa (which writes the
return even then).

## The rest of the core

- `apply_new_version`, `versioned`, `versioned_with`, `Counter`, `change_events` (from
  `admin/fulfillments.rs`, re-exported there for `order_rest`), unchanged.
- `return_guard` / `ReturnGuard` (from `admin/returns.rs`'s `checked` and `Guard`) and
  `owned_active_changes(…, Owner::Return, …)` (its `active_changes`), unchanged in behaviour.
- `OwnedAction` / `add_owned_action`: an action with the owner's key and a `reference`.

## Left to Medusa

- Inbound items with a reason, metadata or a location, on an owner that already has its return,
  their updates and removals.
- Outbound items (`ITEM_ADD` with new line items priced in the order's context, tax lines) and the
  shipping methods (`SHIPPING_ADD` priced from the option).
- Confirming a claim, an exchange, a return request or receive, an order edit: the new order
  version with the actions applied, return and claim items, reservations, and
  `createOrUpdateOrderPaymentCollectionWorkflow` for the difference.
