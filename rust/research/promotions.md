# Cart promotions

How Medusa 2.23.1 applies and removes promotion codes on a cart
(`POST` / `DELETE /store/carts/:id/promotions`). Ported in
`rust/app/src/store/cart_promotions.rs`; recorded in `rust/inputs/zzzz-store-promotions.jsonl`
and `scenarios/cart-promotions.json`. The fixture's promotions come from
`reference/src/scripts/seed-promotions.ts` (called by `seed-extra.ts`).

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/store/carts/[id]/promotions/route.js`, `validators.js`
  (`StoreAddCartPromotions`, `StoreRemoveCartPromotions`: strict `{ promo_codes: string[] }`)
- `core-flows/dist/cart/workflows/update-cart-promotions.js`,
  `refresh-cart-promotion-adjustments.js`, `refresh-cart-shipping-methods.js`,
  `refresh-payment-collection.js`
- `core-flows/dist/cart/steps/get-promotion-codes-to-apply.js`,
  `get-actions-to-compute-from-promotions.js`, `prepare-adjustments-from-promotion-actions.js`,
  `update-cart-promotions.js`, `create-line-item-adjustments.js`,
  `remove-line-item-adjustments.js` (and the shipping method twins)
- `promotion/dist/services/promotion-module.js`: `computeActions`, `listActivePromotions_`
- `promotion/dist/utils/compute-actions/line-items.js`, `shipping-methods.js`, `buy-get.js`,
  `usage.js`, `build-promotion-rule-query-filter-from-context.js`
- `promotion/dist/utils/validations/application-method.js` (what a promotion can be)
- `utils/dist/totals/promotion/index.js`: `calculateAdjustmentAmountFromPromotion`
- `link-modules/dist/services/link-module-service.js`, `link.js`, `repositories/link.js`

## The route

- `POST` with codes runs the workflow with `ADD`; with `promo_codes: []`, `REPLACE`; `DELETE`
  with `REMOVE`. `force_refresh_payment_collection: true`. The answer is `refetchCart` with the
  request's `fields` (`{ cart }`).

## `updateCartPromotionsWorkflow`

1. Lock on the cart id (the locking module), read the cart with `cartFieldsForRefreshSteps`
   (items with totals, adjustments, tax lines, shipping methods, customer, promotions,
   payment collection). `validateCartStep`: a completed cart is a 400.
2. `getPromotionCodesToApply`: start from the **codes of the cart's adjustments** (items and
   shipping methods; not from the `cart_promotion` links). `REMOVE` deletes the body's codes,
   `REPLACE` clears the set; `ADD`/`REPLACE` check each body code with
   `query.graph({ entity: "promotion", filters: { code } })` (no status filter: a draft code
   passes; codes match exactly, case included) and throw
   `400 The promotion code <code> is invalid` for an unknown one, then add them.
3. `refreshCartPromotionAdjustmentsWorkflow`:
   - `computeActions(codes, cart)`: every adjustment with a string code gets a
     `REMOVE_ITEM_ADJUSTMENT` / `REMOVE_SHIPPING_METHOD_ADJUSTMENT` (an adjustment without a code
     stays). Then the active promotions with those codes, plus automatic ones (prefiltered by
     their rules), ordered by `application_method.value` DESC and buy-get first, each computed in
     turn with a shared map of what was applied per item (`appliedPromotionsMap`), so the order
     of several promotions matters. Skipped: limit reached (`PROMOTION_LIMIT_EXCEEDED`), campaign
     budget (`CAMPAIGN_BUDGET_EXCEEDED`), promotion rules not met, an application method currency
     other than the cart's.
   - `prepareAdjustmentsFromPromotionActionsStep` turns them into rows to create / ids to remove,
     and `computedPromotionCodes` = the code of every adjustment created (with repeats).
   - In parallel: soft-delete removed adjustments, create new ones
     (`addLineItemAdjustments`: `code`, `amount`, `is_tax_inclusive`, `item_id`,
     `promotion_id`), and `updateCartPromotionsStep(computedPromotionCodes, REPLACE)`.
4. `updateCartPromotionsStep` with `REPLACE`: every live `cart_promotion` link of the cart is
   dismissed (the link module **soft-deletes** it), then a link is created per promotion of the
   codes. Creating is an `upsertMany` on the primary key `(cart_id, promotion_id)`: a dismissed
   link to the same promotion is revived in place, not inserted again.
5. `refreshCartShippingMethodsWorkflow`: nothing without shipping methods; with some, their
   prices may change and the adjustments are computed again.
6. `refreshPaymentCollectionForCartWorkflow`: nothing without a payment collection.
7. No `cart.updated` event: the workflow emits none of its own.

## `calculateAdjustmentAmountFromPromotion` (standard promotion, items or order)

Items considered (`getValidItemsForPromotion`): `is_discountable`, `subtotal > 0`, with a
quantity, and matching the target rules if any. `subtotal` is the cart module's item total
(unit price × quantity, divided by `1 + rates` when tax inclusive), passed between workflow
steps as a JavaScript number.

- `across` (or a target `order` with no allocation): `lineItemsAmount` = sum of the items'
  subtotals minus what was applied. Per item: `quantity = min(item.quantity, max_quantity)` or
  the item's; `lineItemAmount = (subtotal / quantity) * quantity`; percentage:
  `value / 100 * amount`; fixed: `amount / lineItemsAmount * value`, capped at the amount by
  `x * ((amount * 100 / x) / 100)`; the result is `min(value, amount)`, 0 under `MEDUSA_EPSILON`.
- `each`: `applicable = min(subtotal - applied, (subtotal / quantity) * (max_quantity ?? 1))`;
  percentage: `value / 100 * applicable`; fixed:
  `min(value * min(quantity, max_quantity ?? 1), applicable)`; then `min(.., applicable)`.
- Arithmetic is `MathBN` (exact, divisions at 20 places half up); the amount is stored as a
  big number (`amount` numeric and `raw_amount`).

## What Medusa writes (recorded)

- An adjustment row: `caliadj_` id, `code`, `promotion_id`, `amount`, `raw_amount`,
  `item_id`, `is_tax_inclusive: false`, `description`/`provider_id`/`metadata` null. The computed
  actions reach `createLineItemAdjustmentsStep` through the workflow's JSON: the amount is a
  JavaScript number by then (`14.99971228054801`, not the 20 digits `MathBN` computed), and both
  `amount` and `raw_amount.value` hold its decimal (`0.00021817588776450525` keeps all its digits
  because the number prints them).
- Removing: `deleted_at` and `updated_at` set (the ORM's soft delete flushes `updated_at`).
- A link: `cartpromo_` id, the table's default dates. Dismissing sets `deleted_at` and
  `updated_at`. Creating it again for the same promotion (dismissed in this call or before) keeps
  the row's `created_at` and gives it a **new id** (`upsertMany` on `(cart_id, promotion_id)`
  sets `id` and `deleted_at = null`).
- Events, all module events in one group: `cart.line-item-adjustment.created` /
  `cart.line-item-adjustment.deleted` per adjustment (`{ id }`, object `line_item_adjustment`),
  `LinkCartPromotion.detached` / `LinkCartPromotion.attached` (source
  `CartCartPromotionPromotionLink`, object `LinkCartPromotion`) once per call with `{ id }`: one
  link id as a string, several as a list. No `cart.updated`.
- Nothing at all when there is nothing to remove or apply (a draft code, a shipping promotion on
  a cart without methods, removing a code not applied).
- The answer's `promotions.application_method` carries its `id` after the fields asked for:
  `application_method` is one of the promotion module's joiner aliases, so the planner joins it
  by key (as `shipping_methods` in the cart module). Taught to the reader (`ALWAYS_KEYED` in
  `graph.rs`).

## Port

Answered in Rust (see the module's doc), on an open cart without shipping methods, payment
collection or item tax lines, whose adjustments all have a code, in a store without automatic
promotions, when the codes to apply end up being none (everything removed) or exactly one simple
promotion (standard, active, no campaign, rules, limit or tax-inclusive flag; target `items` or
`order`; `percentage` or `fixed`; `across` or `each`; currency none or the cart's), recomputed
alone after every coded adjustment is removed, with the link upserted.

Left to Medusa: several promotions at once (their order and the shared map of what each
applied), drafts and inactive promotions, campaigns and budgets, rules, buy-get, shipping
promotions, carts with shipping methods or a payment collection, tax lines, unknown codes and
every other error.

Traps:
- The codes to apply come from the adjustments, not the links: a promotion linked with no
  adjustment is dropped by the next call.
- `promo_codes: []` on `POST` is `REPLACE`: it removes everything, like a `DELETE` of every code.
- Item subtotals reach `computeActions` as JavaScript numbers too; the port declines a subtotal
  a number would not hold exactly.
- Two adjustments made by one request share a millisecond, and Medusa's ULIDs are not
  monotonic: their order (and so the order of the sorted rows a recorded case compares) differs
  between runs, and every later case carries those rows. The recorded cases use a fixture cart
  with one item (`CART_PROMO`, added by `tools/fixture_steps.py`), one code at a time, in the file
  recorded last; several items and several codes are checked by `scenarios/cart-promotions.json`,
  which compares rows as sets.
