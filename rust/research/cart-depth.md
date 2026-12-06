# The store cart routes past their success cases

What Medusa 2.23.1 answers when a store cart write fails before writing, and the small widenings
of the success ports that came with it. Ported in `rust/app/src/store/cart_depth.rs` (the
refusals) and in the route modules (`cart_complete.rs`, `cart_taxes.rs`, `cart_shipping.rs`,
`payment_collections.rs`, `payment_session_update.rs`, `cart_actor.rs`). Recorded in
`rust/inputs/zzzzzzzzz-cart-depth.jsonl`, chained in `scenarios/cart-depth.json`.

Sources (under `node_modules/@medusajs/`):
- `framework/dist/http/router.js` (the order of the global middlewares),
  `middlewares/ensure-publishable-api-key.js`, `middlewares/authenticate-middleware.js`,
  `zod/zod-helpers.js` (`zodValidator`, `formatError`), `utils/validate-body.js`
- `medusa/dist/api/store/carts/middlewares.js`, `validators.js`, each `[id]/*/route.js`;
  `store/payment-collections/middlewares.js`, `validators.js`, `route.js`,
  `[id]/payment-sessions/route.js`, `[id]/payment-sessions/[session_id]/route.js`;
  `api/utils/validators.js` (`WithAdditionalData`, `createSelectParams`),
  `api/utils/common-validators/common.js` (`AddressPayload`)
- `core-flows/dist/cart/workflows/`: `add-to-cart.js`, `create-carts.js`, `update-cart.js`,
  `update-line-item-in-cart.js`, `update-tax-lines.js`, `add-shipping-method-to-cart.js`,
  `list-shipping-options-for-cart-with-pricing.js`, `update-cart-promotions.js`,
  `transfer-cart-customer.js`, `complete-cart.js`, `get-variants-and-items-with-prices.js`,
  `create-payment-collection-for-cart.js`; `line-item/workflows/delete-line-items.js`
- steps: `validate-cart.js`, `find-sales-channel.js`, `validate-sales-channel.js`,
  `find-or-create-customer.js`, `get-variant-price-sets.js`, `confirm-inventory.js`,
  `validate-cart-shipping-options.js`, `get-promotion-codes-to-apply.js`,
  `validate-cart-items.js`, `validate-cart-payments.js`, `tax/steps/get-item-tax-lines.js`,
  `line-item/steps/validate-line-items-in-cart.js`,
  `payment-collection/steps/validate-payment-provider-in-region.js`,
  `validate-payment-sessions-deletable.js`; `cart/utils/prepare-confirm-inventory-input.js`
- `fulfillment-manual/dist/services/manual-fulfillment.js` (`validateFulfillmentData` gives the
  data back).

## The order of a store request

1. The body parser.
2. `ensurePublishableApiKeyMiddleware` on `/store`: no `x-publishable-api-key` (or an empty one:
   `isPresent`) is `400 not_allowed "Publishable API key required in the request header: ..."`,
   whatever the route, cart or body. A key that is unknown or revoked is another 400 (left to
   Medusa: this port does not answer it).
3. The locale middleware, then `authenticate("customer", ["bearer", "session"],
   { allowUnauthenticated: true })`. A header whose token `jsonwebtoken` refuses is no token:
   `getAuthContextFromJwtToken` returns `null`. `cart_actor::actor` now takes as anonymous what
   can never be a token (no `<scheme> <token>`, a scheme other than bearer, a token that is not
   three dot-separated parts: `jwt malformed`); a well-formed token it cannot verify still goes
   to Medusa.
4. The route's middlewares: `POST /store/carts/:id/customer` first runs the strict
   `authenticate("customer", ["session", "bearer"])`: no auth context is
   `401 { "message": "Unauthorized" }`. Then `validateAndTransformBody`, then
   `validateAndTransformQuery` (`createSelectParams`, strict: an unknown key is
   `Invalid request: Unrecognized fields: '<key>'`).
5. The handler and its workflow.

`zodValidator` makes every object schema strict, keeps at most three issues and joins their
messages with `; `: each field's issue in the schema's order, then the unknown keys in the
body's order. Recorded messages: `Field 'x' is required`, `Expected type: '<type>' for field
'x', got: '<value as a template literal prints it>'`, `Value for field 'x' too small, expected
at least: '0'` (for `gt(0)` and `gte(0)` alike), `Unrecognized fields: 'a, b'`,
`Invalid email address`. `StoreCalculateCartTaxes` is `createSelectParams()` used as the body
schema: `{ fields?: string }`, strict. `StoreAddCartShippingMethods` is a union of an option
and a list: a body object without `option_id` is the odd
`Expected type: 'array' for field 'option_id', got: 'undefined'` (`formatUnionError` takes the
array branch's expected type and the object branch's path). `CreateCart.items` is not strict
inside; its issues carry their path (`items, 0, quantity`).

## The workflows' refusals, in step order

- `addToCartWorkflow`: lock, the cart (`Cart id not found: <id>`, 404), `validateCartStep`
  (`Cart <id> is already completed.`), `getVariantPriceSetsStep` (a variant without a price set:
  another 400, left to Medusa), `prepareVariantsAndItemsWithPricesStep` (every missing variant
  or variant of an unpublished or deleted product, in item order: `Variants a, b do not exist or
  belong to a product that is not published`), then `confirmVariantInventoryWorkflow`: for a
  managed variant without backorders, with an inventory item and a level at a location of the
  cart's sales channel, the stock (stocked minus reserved, summed over the channel's live
  locations) must cover `required_quantity × quantity` for every inventory item, or
  `400 { code: "insufficient_inventory", type: "not_allowed", message: "Some variant does not
  have the required inventory" }`. With one matching item to merge into (no custom price, no
  metadata), the quantity checked is the sum.
- `createCartWorkflow`: the key's sales channel, the region and `findOrCreateCustomerStep` in
  parallel (a token whose customer is gone: `Customer with id: <id> was not found`, 404), then
  the same variant, price and stock checks per item (no merge).
- `updateLineItemInCartWorkflow`: lock, the cart (404), the item among its live items
  (`Line item with id: <id> was not found`, 404). `validateCartStep` runs beside the update's
  own steps: on a completed cart Medusa writes the item and compensates it (its `updated_at`
  moves, recorded), so that 400 stays Medusa's.
- `deleteLineItemsWorkflow`: lock, `validateLineItemsInCartStep` only: the item must be live in
  that cart (the cart is never read: a missing cart is the item's 404, a completed one is not
  refused).
- `updateCartWorkflow`: lock, the cart (404), then `validateCartStep` beside the sales channel and
  customer steps and `updateCartsStep` (a completed cart is written and compensated, its
  `updated_at` moves: left to Medusa; with its customer gone the 404 of the customer step comes
  first, recorded), the steps (a guest customer created there is deleted by the compensation),
  `prepareCartToUpdateStep` (`Country with code <code> is not within region <name>`, compared as
  given), `updateCartsStep` (`Address with id "<id>" not found`, 404, for an address id no live
  address has; a `null` directly in an array of the update is a `TypeError`: 500
  `unknown_error`). Answered only for a body of addresses and metadata on a cart whose channel is
  live and enabled and whose customer, if any, exists.
- `transferCartCustomerWorkflow`: the cart (404), then the customer
  (`Customer id not found: <id>`, 404).
- `updateTaxLinesWorkflow` (forced): the cart (404), `validateCartStep`, then
  `country code is required to calculate taxes` without a shipping country.
- `addShippingMethodToCartWorkflow`: lock, the cart (404), `validateCartStep`, the listing,
  then `Shipping Options are invalid for cart.` for an option that does not exist (answered when
  the cart has a region, a currency and a live sales channel, which the listing needs).
- `updateCartPromotionsWorkflow`: lock, the cart **without** `throwIfKeyNotFound`: a missing cart
  reaches `validateCartStep` as `undefined` (500 `unknown_error`); a completed one its 400; on an
  add, `The promotion code <code> is invalid` for the first code no live promotion has (exact
  match: `pct10` is not `PCT10`; a draft promotion is a valid code here).
- `completeCartWorkflow` (`throwOnError: false`): on an error the route reads the cart first, so
  a missing cart is `Cart with id '<id>' not found` (404); then `Cannot complete a cart with no
  items`; then, when the cart has to be paid (`credit_line_total >= 0 && total <= 0` skips it),
  `Payment collection has not been initiated for cart` and
  `Payment sessions are required to complete cart` (no session `pending`, `requires_more`,
  `authorized`, `captured` or `pending_authorization`).
- `POST /store/payment-collections`: the route answers the cart's collection when the link
  exists; otherwise `createPaymentCollectionForCartWorkflow`: lock, the cart (404).
- `createPaymentSessionsWorkflow`: the collection without `throwIfKeyNotFound` (missing: a
  `TypeError` before any write for an anonymous request, 500; with a customer the account holder
  step could write first, left to Medusa), `validatePaymentProviderInRegionStep` (answered here
  only when it returns early: no live cart with a region, or a completed one), then
  `validatePaymentSessionsDeletableStep`: the first session `pending_authorization`, or
  `authorized`/`captured` with a payment not canceled and not fully refunded, is
  `can't be replaced ...` (400 `not_allowed`); answered when exactly one session would be
  refused (the sessions come without an ORDER BY).

None of the answered refusals writes before failing (checked on the recorded cases: the database after each is
the one before). Each refusal that reads the cart runs under the cart's lock like the port's
writes (ADR-020).

## Widened success cases

- `POST /store/carts/:id/complete` (`cart_complete.rs`): a customer's token and a JSON body are
  answered as their absence (the route reads neither).
- `POST /store/carts/:id/taxes` (`cart_taxes.rs`): a customer's token, and a body of `{ fields }`
  (validated, never read).
- `POST /store/carts/:id/shipping-methods` (`cart_shipping.rs`): a list of one option, and the
  method's `data` (the manual provider gives it back, the method stores it).
- `POST /store/payment-collections` and `.../payment-sessions/:session_id`: a customer's token
  (neither route reads the actor; creating a session does: anonymous only).
- `POST /store/carts` with a malformed token (see above): an anonymous cart.

## Left to Medusa

The success cases still declined by their ports (metadata on items, quantities that are not
whole, carts with tax lines or several matching items, cart updates of region, promotions,
locale, an email already used, a sales channel), a key that is present but not valid, a token
that is well formed but not verified here, issues inside an address, a list of several shipping
options, prices that are not one plain price, the inventory errors other than the shortage,
provider checks of a region, and the customer branch of a session on a missing collection.
