# Refreshing the payment collection

How Medusa 2.23.1 keeps a cart's payment collection in step with the cart, and what rustdusa
ports. Ported in `rust/app/src/store/payment_refresh.rs`, called by `cart_items.rs` (add, change,
remove an item), `cart_update.rs` and `cart_shipping.rs`; checked by
`scenarios/cart-payment-refresh.json`, the step "add item with payment collection" of
`scenarios/cart-payment.json` and the recorded cases `zzzz-payment-refresh`.

Sources (under `node_modules/@medusajs/`):
- `core-flows/dist/cart/workflows/refresh-payment-collection.js`, `refresh-cart-items.js`
  (the caller), `add-to-cart.js`, `update-line-item-in-cart.js`, `update-cart.js`,
  `add-shipping-method-to-cart.js`, `update-tax-lines.js` and `update-cart-promotions.js`
  (both call it only with `force_refresh_payment_collection`, which `refreshCartItemsWorkflow`
  sets to false)
- `core-flows/dist/cart/utils/fields.js` (`cartFieldsForRefreshSteps`)
- `core-flows/dist/payment-collection/workflows/delete-payment-sessions.js`,
  `steps/delete-payment-sessions.js`, `steps/update-payment-collection.js`
- `payment/dist/services/payment-module.js` (`updatePaymentCollections`,
  `deletePaymentSession`)
- `utils/dist/modules-sdk/medusa-service.js` (`interceptEntityMutationEvents`: the ORM's
  `afterUpdate` is the module's `updated` event, `afterDelete` its `deleted`),
  `utils/dist/dal/mikro-orm/big-number-field.js` (how a raw value is written)

## The workflow

`refreshCartItemsWorkflow` ends with `refreshPaymentCollectionForCartWorkflow({ cart:
refetchedCart })`. With a cart given, it only runs when that cart has a `payment_collection`;
then it reads the cart again (`id`, `region_id`, `currency_code`, `total`, `raw_total`,
`payment_collection.{id, raw_amount, amount, currency_code, payment_sessions.id}`), after every
write of the calling workflow (items, tax lines, promotions). `validateCartStep` (a completed
cart throws), the lock on the cart id, then:

- `MathBN.eq(payment_collection.raw_amount, cart.raw_total)` and the same `currency_code`:
  nothing at all.
- Otherwise, in parallel:
  - `deletePaymentSessionsWorkflow({ ids: every session of the collection })`: for each, the
    provider's `deletePayment` (system: `{ data: {} }`) and a **hard delete** of the row;
    `payment.payment-session.deleted` `{ id }` each. No status is checked here (unlike
    `createPaymentSessionsWorkflow`).
  - `updatePaymentCollectionStep({ selector: { id }, update: { amount: cart.raw_total,
    currency_code } })`: the module lists the collection and updates it. The big number setter
    turns the raw total into `amount` = its JavaScript number and `raw_amount` =
    `{ value: trimZeros(value), precision: 20 }` (the precision of the row's own raw value);
    the ORM writes only what changed and `updated_at`. `payment.payment-collection.updated`
    `{ id }`, metadata `{ source: "payment", object: "payment_collection", action: "updated" }`.

Both are module events (internal) in the calling workflow's group, so they are released with
its `cart.line-item.*`, `cart.shipping-method.*`, `cart.cart.updated` and `cart.updated`. The
order of the two is not fixed (parallel steps); the scenarios and the recorded cases compare
events as sets. A cart with no collection: nothing (no event, no write).

The amount is the same total the cart's read answers (`decorateCartTotals`), so a cart update
that does not change the total (email, metadata, an address with no tax rate) leaves the
collection and its sessions as they are; adding, changing or removing an item, or choosing a
shipping method of another price, deletes the sessions and updates the amount. Removing the last
item updates the amount to 0.

## What rustdusa answers, what it leaves to Medusa

`payment_refresh::refresh` runs in the caller's transaction after its writes, so it reads the
total the caller leaves. It does the write described above when the cart has one link to one
live `not_paid` collection in the cart's currency, no tax line, adjustment or credit line (the
totals with those were not compared for a collection's amount), and the collection has no
session or one session of `pp_system_default` in `pending`, `requires_more`, `error` or
`canceled` with no payment row. The new amount must be one a JavaScript number prints the same
(`exact_amount`, as for the collection's create). No collection, or the same amount: nothing.

Anything else makes the route decline before it commits, and the request goes to Medusa: several
sessions (Medusa deletes them in parallel), other providers (their sessions live outside
Postgres), a collection authorized or deleted, several links, a different currency, a total with
tax lines or adjustments, an amount a number does not hold.

The three routes no longer decline a cart only because it has a collection; what they declined
for other reasons (an address for the line items, a shipping method for the cart update) is
unchanged.

**Known gap:** the lock, as for the other cart routes (Medusa's locking module; rustdusa locks
the cart row, and the collection row here).
