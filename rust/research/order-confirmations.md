# Order change confirmations, batch 8

What Medusa 2.23.1 writes when an order change is confirmed, what rustdusa ports
(`rust/app/src/order_changes.rs`, `confirm_return_request`; the route in
`rust/app/src/admin/returns.rs`), and the refusals and validations of the order change routes
added in the same unit. Checked by `scenarios/admin-return-writes.json` (step "confirm the
request", answered by Rust), the other order change scenarios, and the recorded cases
`zzzzzzzzzz-confirm`.

Sources (under `node_modules/@medusajs/`): `core-flows/dist/order/workflows/return/
confirm-return-request.js`, `order/steps/confirm-order-changes.js`,
`order/steps/return/create-return-items-from-actions.js`,
`order/workflows/create-or-update-order-payment-collection.js`,
`order/workflows/create-order-payment-collection.js`,
`payment-collection/workflows/cancel-payment-collection.js`, `payment/steps/cancel-payment.js`,
`order/dist/services/order-module-service.js` (`confirmOrderChange_`,
`getAndValidateOrderChange_`, `applyOrderChanges_`), `order/dist/utils/apply-order-changes.js`,
`utils/dist/totals/cart/index.js` (`decorateCartTotals`' pending difference); lab runs through
`tools/check.sh`.

## `POST /admin/returns/:id/request` (`confirmReturnRequestWorkflow`)

1. The return (`404 Return id not found`), its order, the change filtered by the order, the
   return and `pending`/`requested` (`list: false`); `throwIfIsCancelled` on the order and the
   return, `throwIfOrderChangeIsNotActive`.
2. `previewOrderChangeStep`: the answer's `order_preview`, worked out **before** anything is
   written.
3. `createReturnItemsFromActionsStep`: one `return_item` per `RETURN_ITEM` action, in the actions'
   `ordering`: `item_id` the action's `reference_id`, `reason_id`, `quantity`, `note` the action's
   `internal_note`, `metadata` the details' or `{}`. Event `order.return-item.created` each. No
   item: `400 Order return request should have at least 1 item` (after the preview).
4. A return shipping method (`SHIPPING_ADD` of the return) creates a return fulfillment: not
   ported (declined).
5. In parallel: `updateReturnsStep` (`status` `requested`, `requested_at`; `order.return.updated`),
   `confirmOrderChanges`, `emitEventStep("order.return_requested", { order_id, return_id })`.
6. `confirmOrderChange_`: the change `confirmed` (`confirmed_at`, `confirmed_by` the user;
   `order.order-change.updated`), each action `applied` (`order.order-change-action.updated`
   each; the amount stays `null`), then `applyOrderChanges_`: the new version
   (`order_item` rows with the actions' quantities and the formatted item's `unit_price`,
   `order.order-item.created` each; the `order_shipping` rows copied with their own dates,
   `order.order-shipping.created` each; the `order_summary` with `getSummaryFromOrder`'s totals,
   numbers as JavaScript writes them (`40`, not `40.0`), `order.order-summary.created`; the
   order's `version`, `order.order.updated`).
7. `createOrUpdateOrderPaymentCollectionWorkflow`: the amount pending is the query's `summary`,
   which `decorateCartTotals` rewrites as the new total less the items' requested return totals
   less the transactions (lab: total 40, 20 requested, collection of 20). The order's collections
   in `not_paid`, `awaiting`, `authorized`, `partially_authorized` (first row): an `authorized`
   one is recreated when something is pending: `cancelPaymentCollectionWorkflow` (status
   `canceled`, `payment.payment-collection.updated`; the payments not captured get `canceled_at`,
   `payment.payment.updated`) and `createOrderPaymentCollectionWorkflow` (a `not_paid` collection
   for the amount, `payment.payment-collection.created`, the order link and
   `LinkOrderPaymentCollection.attached`).

The route answers `{ order_preview, return }`, the return read with the retrieve defaults.

### What rustdusa answers

A request with no query string, for a return of its own (no claim, exchange or refund amount)
with no return items yet, whose order has exactly one active change, the return's
`return_request` with only `RETURN_ITEM` actions (whole quantities, details `reference_id`,
`quantity`, `reason_id`, `metadata`), not applied; an order the preview builds and whose version
`versioned_with` copies (no transaction, credit line, adjustment, shipping row of a return, claim
or exchange; one summary); a whole pending amount; no active collection, or one `authorized` with
nothing captured. Everything else goes to the refusals (404, canceled order or return, no active
change), then to Medusa.

## Other confirmations

Left to Medusa: the receive confirmation (a 500 after writing in the lab), claims and exchanges
(`confirmClaimRequestWorkflow`, `confirmExchangeRequestWorkflow`: outbound items priced in the
order's context, reservations, return fulfillments), order edits (`confirmOrderEditRequestWorkflow`
replaces reservations as well), draft order edits.

## Refusals and validation added

- `validation::layer` now runs the body and query schemas of every `POST` of claims, exchanges,
  returns and order edits (generated by `tools/zod_schemas.js`; the order edit routes have no query
  schema, `AdminGetOrdersOrderParams` for the others).
- A plain `fields` query (names of letters, digits and `_`) no longer sends the refusals of these
  routes to Medusa: the query schema accepts it and `prepareRetrieveQuery` has no `allowed` list
  there, and a refusal does not read it. The order edit routes read no query at all.
- Beginning a claim, an exchange or a return on an order with an active change: Medusa creates the
  owner, `createOrderChange_` throws `400 Order (<id>) already has an existing active order
  change`, the compensation deletes the row (no row, no event). The `display_id` sequence value
  stays spent: rustdusa calls `nextval` on `order_claim_display_id_seq`,
  `order_exchange_display_id_seq` or `return_display_id_seq` and answers the 400.
- `POST /admin/order-changes/:id` with a missing change is `updateOrderChangesStep`'s 404 whatever
  the body (`carry_over_promotions` included).
- `GET /admin/orders/:id/preview`: the query's 400 (`AdminGetOrdersOrderParams` without its
  `version`, a preprocess the generator does not model: a query naming it is declined) and
  `retrieveOrder`'s `404 Order with id: <id> was not found`.
