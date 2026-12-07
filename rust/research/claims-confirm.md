# Confirming claims, batch 9

What Medusa 2.23.1 does on `POST /admin/claims/:id/request` (`confirmClaimRequestWorkflow`) and
what rustdusa ports (`rust/app/src/order_changes.rs`: `confirm_claim_request` on the shared
`confirm_owned`; the route in `rust/app/src/admin/claims.rs`: `confirm_request`). Checked by
`scenarios/claims-confirm.json` (an order made by checkout and fulfilled, then four claims: a
claimed item only, claimed and returned items, no item, a returned item only).

Sources (under `node_modules/@medusajs/`): `core-flows/dist/order/workflows/claim/
confirm-claim-request.js`, `order/steps/claim/create-claim-items-from-actions.js`,
`order/steps/return/create-return-items-from-actions.js`, `order/steps/confirm-order-changes.js`,
`order/workflows/create-or-update-order-payment-collection.js`,
`payment-collection/steps/update-payment-collection.js`, `payment/dist/services/payment-module.js`
(`updatePaymentCollections`), `order/dist/services/order-module-service.js`
(`confirmOrderChange_`, `applyOrderChanges_`), `order/dist/utils/apply-order-changes.js`,
`order/dist/utils/actions/write-off-item.js`, `utils/dist/totals/cart/index.js` (pending
difference), `medusa/dist/api/admin/claims/[id]/request/route.js`, `query-config.js`.

## The workflow

1. The claim (`404 OrderClaim id not found`), its order, the change of the claim in `pending` /
   `requested` (`list: false`); `throwIfIsCancelled(order)`, `throwIfIsCancelled(claim,
   "Claim")`, `throwIfOrderChangeIsNotActive` (already ported as refusals).
2. The actions split: `RETURN_ITEM` → return items; `ITEM_ADD` and `WRITE_OFF_ITEM` → claim
   items (`claimId` the first one's `claim_id`, `returnId` the first return item's `return_id`).
3. `previewOrderChangeStep`: the answer's `order_preview`, before anything is written.
4. In parallel: `createOrderClaimItemsFromActionsStep` (one `order_claim_item` per action:
   `item_id`, `quantity`, `note` the action's `internal_note`, `metadata` or `{}`; `reason` the
   details' for a write-off, `is_additional_item: true` for an added item; event
   `order.order-claim-item.created` each) and `createReturnItemsFromActionsStep` (as for
   returns: `order.return-item.created` each). Both run with empty lists too (nothing written).
5. `confirmIfClaimItemsArePresent`: neither list has a row → `400 invalid_data Order claim
   request should have at least 1 item` (after the preview; nothing was written, so nothing to
   compensate).
6. `confirmOrderChanges`: the change `confirmed` (`confirmed_by`, `confirmed_at`), actions
   applied, the new version (`applyOrderChanges_`): `written_off_quantity` grows by the claimed
   quantities, `return_requested_quantity` by the returned ones. A write-off changes no total.
7. A return with items: `updateReturnsStep` (`requested`, `requested_at`;
   `order.return.updated`).
8. A claim shipping method (`SHIPPING_ADD` of the claim): reservations for the additional items
   (`reserveInventoryStep`, `reservation-item.created`). A return shipping method: a return
   fulfillment and its link. Neither is ported.
9. `createOrUpdateOrderPaymentCollectionWorkflow` (pending = new total − items' requested return
   totals − transactions): no collection → a `not_paid` one for a positive amount; an
   `authorized` one → canceled and recreated when positive; a `not_paid` / `awaiting` one →
   `updatePaymentCollectionStep` with the amount when it is ≥ 0 (the ORM writes `amount`,
   `raw_amount`, `updated_at`; `payment.payment-collection.updated`).
10. `order.claim_created` `{ order_id, claim_id }`.

The route answers `{ order_preview, claim, return }`: the claim refetched with
`retrieveTransformQueryConfig` (`defaultAdminDetailsClaimFields`), the return (when the claim
has one) with `defaultAdminDetailsReturnFields`; `return` is left out when undefined.

## What rustdusa answers

No query string, an admin bearer token, a claim whose change is the order's only active change,
of type `claim`, holding only `WRITE_OFF_ITEM`s of the claim (at most one: the claim reader reads
`claim_items` with no `ORDER BY`; details `reference_id`, `quantity`, `reason`, `metadata`) and
`RETURN_ITEM`s of the claim's return, none applied; an order the preview and `versioned_with`
take (no transaction, credit line, adjustment, shipping row of a return, claim or exchange); a
whole pending amount; no collection, one `authorized` with nothing captured, or one `not_paid`
whose amount changes. A change with no action is the 400 above (after checking the preview
builds). Everything else (added items, shipping methods, reservations, return fulfillments, an
`awaiting` collection) goes to the refusals, then to Medusa.

The payment collection update is shared with `POST /admin/returns/:id/request`, which now also
answers when the order has a `not_paid` collection.

## Reads

- `GET /admin/claims?status=…`: the validator takes `status` but `OrderClaim` has no such
  column, so the query fails: `500 unknown_error` (recorded case
  `zzzzzzzzz-list-filters-053-claims-status`). Answered for `status` as a string or a list.
- `GET /admin/claims` with no claim on the page answers the empty page whatever the fields name
  among the columns, `*` and the item lists (`*claim_items`, `fields=*`).
- `GET /admin/claims/:id` of a missing claim answers its 404 with `order.id` among the fields too.

## The previous version's summary (Medusa quirk, ported)

`applyOrderChanges_` lists the order with `summary`; the order module's formatter
(`transform-order.js`: `mainOrder.summary = mainOrder.summary?.[0]?.totals`) hands back the
summary row's own `totals` object, and `decorateCartTotals` (run on the listed order because it
asks for `total`) sets its `pending_difference` to the total less the requested return totals
less the transactions of the order **before** the change. MikroORM sees the JSON changed and
writes it back on flush: the current version's summary gets `pending_difference` and
`raw_pending_difference` rewritten, `updated_at`, and `order.order-summary.updated`. Nothing is
written when the value is the same (no return requested yet). Seen in the lab (claims-confirm,
fourth claim: version 4's summary from 40 to 30). `confirm_owned` does the same for the claim
and return confirmations.

## ITEM_ADD (outbound items): what porting it takes

Not ported in batch 9 (the outbound item routes and any change holding an `ITEM_ADD` go to
Medusa). What Medusa does, read from the source, for whoever ports it next (exchanges, order
edits and draft orders need the same action):

1. `orderClaimAddNewItemWorkflow` (same shape in `orderExchangeAddNewItemWorkflow`,
   `orderEditAddNewItemWorkflow`): the claim, the order (`fieldsToComputeAdjustmentsForPreview`),
   the active change; the guard; then `addOrderLineItemsWorkflow`.
2. `addOrderLineItemsWorkflow`: the order with `fieldsForPricingContext`, the sales channel, the
   region, `findOrCreateCustomerStep` (a guest order may create a customer!), the
   `setPricingContext` hook, `getVariantsAndItemsWithPrices` (the cart pricing: calculated price
   in the order's currency and region, `is_tax_inclusive` from price preferences;
   `prepareLineItemData` without a `cartId`, so no `order_id`), `confirmVariantInventoryWorkflow`
   (stock at the sales channel's locations, errors as for carts), `getTranslatedLineItemsStep`
   (the order's `locale`), `createOrderLineItemsStep`: `order_line_item` rows only (no
   `order_item`, since the data carries no `order_id`), `order.order-line-item.created`.
   Rust building blocks: `store/cart_items.rs` (`plain_price`, the variant reads of
   `insert_item`), `store/cart_complete.rs` (the `order_line_item` insert from a cart line).
3. `updateOrderTaxLinesWorkflow` for the new item ids: the tax provider's lines for the order's
   shipping address and the item (`taxes.rs` has the cart side), `order_line_item_tax_line`
   rows and their events.
4. `createOrderChangeActionsWorkflow`: one `ITEM_ADD` per item, details `reference_id` (the
   new line item), `quantity`, `unit_price` (the body's or the line item's), `metadata`;
   reference `order_claim`; `order.order-change-action.created`.
5. `computeAdjustmentsForPreviewWorkflow` (nothing without promotions),
   `refreshClaimShippingWorkflow` (nothing without shipping methods), the preview.
6. The preview: `item-add.js` pushes `{ id, order_id, return_id, claim_id, exchange_id,
   unit_price, compare_at_unit_price, quantity, metadata? }` and adds `unit_price × quantity`;
   `includeTaxLinesAndAdjustmentsToPreview` replaces it with the listed line item (with
   `adjustments` and `tax_lines`, `raw_unit_price`/`raw_compare_at_unit_price` removed),
   `actions`, `quantity`, `unit_price`, `compare_at_unit_price || null`, the virtual
   adjustments and `detail: { ...itemToUpsert, ...item }`. `build_preview` in
   `order_changes.rs` declines `ITEM_ADD` today.
7. Confirming: an `order_claim_item` with `is_additional_item: true` per `ITEM_ADD`, a new
   `order_item` row for the added line item in the new version (`applyChangesToOrder`), and with
   a claim shipping method the reservations (`reserveInventoryStep`,
   `reservation-item.created`). `confirm_owned` declines any `ITEM_ADD`.

## Left to Medusa

Outbound items (`orderClaimAddNewItemWorkflow`: a priced line item in the order's context, tax
lines), shipping methods, confirming with them (reservations, return fulfillment), and canceling
a claim (`cancelOrderClaimWorkflow`: a claim without a return reads the return with no id;
`deleteReservationsByLineItemsStep` with an empty list; `cancelClaim` and `cancelReturn` each
confirm a new order change and version).
