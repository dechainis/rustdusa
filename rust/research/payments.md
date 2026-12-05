# Payments (system provider)

How Medusa 2.23.1 runs the payment step of a checkout with its one generic provider,
`pp_system_default`, and what rustdusa ports. Ported in `rust/app/src/store/payment_collections.rs`;
checked by `scenarios/cart-payment.json` and the recorded cases `zz-payment-collections`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/store/payment-collections/`: `route.js`, `[id]/payment-sessions/route.js`,
  `middlewares.js`, `validators.js`, `query-config.js`, `helpers.js`
- `core-flows/dist/cart/workflows/create-payment-collection-for-cart.js`,
  `refresh-payment-collection.js`, `complete-cart.js`; `cart/steps/validate-cart.js`,
  `create-payment-collection.js`
- `core-flows/dist/payment-collection/workflows/create-payment-session.js`,
  `delete-payment-sessions.js`; steps `validate-payment-provider-in-region.js`,
  `validate-payment-sessions-deletable.js`, `try-create-payment-session.js`,
  `delete-payment-sessions.js`
- `payment/dist/services/payment-module.js` (`createPaymentCollections`, `createPaymentSession`,
  `deletePaymentSession`, `authorizePaymentSession`), `payment-provider.js`,
  `providers/system.js`, models `payment-collection.js`, `payment-session.js`
- `link-modules/dist/definitions/cart-payment-collection.js`, `services/link-module-service.js`
- Redis `MONITOR` and the event log while Medusa ran the scenario (ground truth for events),
  and the rows it left.

## Store API routes

There is no `GET` for a payment collection in the Store API. The three routes are all `POST`:

- `POST /store/payment-collections` `{ cart_id }` (strict body). Fields: defaults `id`,
  `currency_code`, `amount`, `*payment_sessions`; allowed also `status`, `payment_providers`
  and some session fields. Fields outside the allowed list are dropped (a `metadata` or
  `created_at` asked for is not written).
  1. Reads the `cart_payment_collection` link for the cart, with `payment_collection.<field>`.
  2. If there is one, answers it: **no write, whatever the cart's state** (a completed or
     deleted cart's collection is answered too).
  3. Otherwise runs `createPaymentCollectionForCartWorkflow` and reads the link again.
- `POST /store/payment-collections/:id/payment-sessions` `{ provider_id, data? }` (strict).
  Runs `createPaymentSessionsWorkflow` with `customer_id: req.auth_context?.actor_id`, then
  `refetchEntity("payment_collection", id, fields)`.
- `POST /store/payment-collections/:id/payment-sessions/:session_id` `{ client_data }`
  (`updatePaymentSessionClientDataWorkflow`): not ported.

## `createPaymentCollectionForCartWorkflow`

- `acquireLockStep` on the cart id (the locking module), read the cart (`id`, `completed_at`,
  `currency_code`, `total`, `raw_total`, `payment_collection.id`), throw 404
  `Cart id not found: <id>` when missing.
- `validateCartStep`: completed → 400 `Cart <id> is already completed.`;
  `validateExistingPaymentCollectionStep`.
- `createPaymentCollectionsStep([{ currency_code, amount: cart.raw_total }])`: the module
  lower-cases the currency and inserts the row. `amount` is the BigNumber's `numeric`
  (`toNumber()` of the raw value), `raw_amount` `{ value: trimZeros(raw value), precision: 20 }`,
  `status` `not_paid`, the other amounts, `metadata` and `completed_at` null,
  `created_at = updated_at`.
- `createRemoteLinkStep`: a `cart_payment_collection` row (`capaycol_` id); its dates are the
  table's defaults (`now()`, microseconds).
- Events, one group, both module events (`internal`, priority 2097151):
  `payment.payment-collection.created` `{ id }` with metadata
  `{source: "payment", object: "payment_collection", action: "created"}`, then
  `LinkCartPaymentCollection.attached` `{ id: <capaycol id> }` with
  `{source: "CartCartPaymentPaymentCollectionLink", object: "LinkCartPaymentCollection",
  action: "attached"}`. No workflow event.

The cart's `total` is the cart module's (`decorateCartTotals`, ported in `totals.rs`): items and
shipping methods with their tax lines and adjustments, minus credit lines. rustdusa answers only
carts with none of those three (not compared for this route), and only when the total's raw
value prints the same as a JavaScript number (`22.75`), so the `numeric` column and the raw value
agree as Medusa writes them. An empty cart gets a collection of amount 0.

## `createPaymentSessionsWorkflow` (anonymous, system provider)

1. Read the collection with `payment_sessions.*` and each session's payment.
2. `validatePaymentProviderInRegionStep`: through the collection's cart; skipped when there is
   no cart, no region or the cart is completed; otherwise the provider must be linked to the
   region (`region_payment_provider`), else 400
   `Payment provider <id> is not enabled in the cart's region <region>.`. `is_enabled` is not
   looked at. An unknown collection fails later with a **500** `unknown_error`.
3. `validatePaymentSessionsDeletableStep`: a `pending_authorization` session, or an
   `authorized`/`captured` one whose payment is not cancelled nor fully refunded, makes it 400
   `not_allowed`.
4. With a customer: an account holder (`createPaymentAccountHolderStep`) and its link. Not for
   an anonymous shopper.
5. `deletePaymentSessionsWorkflow`: every previous session, through the provider
   (`deletePayment` → `{ data: {} }` for system) then a **hard delete** of the row, in parallel.
6. `tryCreatePaymentSessionStep` → `createPaymentSession`: one row, after the provider's
   `initiatePayment` (system: `{ data: {}, id: randomUUID() }`, no status), in one flush:
   `data` = `{ ...input.data, ...provider data }` (the body's `data`, or `{}`), `status`
   `pending`, `context` `{}` (its `customer` and `account_holder` keys are `undefined`),
   `metadata` `{}`, the collection's amount and currency, `created_at = updated_at`.
   The provider gets `data` with `session_id` added; that copy is not stored.
7. Events, one group, module events: `payment.payment-session.deleted` for the previous session,
   then `payment.payment-session.created`. No `payment-session.updated`, no workflow event.

The session's amount comes from the collection's `amount` read through a JavaScript number; its
raw value is `BigNumber(number).raw`, trimmed. rustdusa requires the collection's `amount` and
`raw_amount` to agree and to be a number JavaScript prints the same.

## What rustdusa answers, what it leaves to Medusa

Answered: the requests above for an anonymous shopper (no `Authorization`, no cookie), a JSON
body of exactly those keys, a query of only `fields`; the collection create when the cart has
no live link yet (open cart, plain total) or has exactly one link to a live collection; the
session for `pp_system_default` on a `not_paid` collection linked to one open cart whose region
has the provider linked and enabled, with at most one previous session of the same provider in
`pending`, `requires_more`, `error` or `canceled` and without a payment row; `data` only when it
is a plain object (strings, booleans, null, safe integers, nested).

Forwarded: other providers (their sessions live outside Postgres), a logged-in customer
(account holders), several previous sessions (Medusa deletes them in parallel: the event order is
not fixed), a collection without a cart (an order's), a cart with tax lines, adjustments or credit
lines, and every error.

The answer is read by the generic reader from the payment module (`PaymentCollection`, with
`payment_sessions` and their `payment` as `{ id }` or `null`). When the reader declines after a
write: for the collection, the original request is forwarded (Medusa's route now finds the link
and only reads); for a session, Medusa is asked `POST /store/payment-collections { cart_id }`
with the same query, which reads the same collection without writing.

**Known gap:** the lock. Medusa locks the cart in `createPaymentCollectionForCartWorkflow` with
its locking module; rustdusa locks the cart row (and the collection row for a session).

## Refreshing the collection when the cart changes

`refreshPaymentCollectionForCartWorkflow` runs inside `refreshCartItemsWorkflow` (which the
line item, cart update and shipping method workflows end with), `updateTaxLinesWorkflow`,
`updateCartPromotionsWorkflow` and `createCartWorkflow`. When the cart has a collection whose `raw_amount` differs from the cart's
`raw_total` (or its currency differs), it deletes **every** session (hard delete,
`payment.payment-session.deleted` each) and updates the collection's `amount`, `raw_amount` and
`currency_code` (`payment.payment-collection.updated`); otherwise it does nothing. The cart routes
declined a cart with a live `cart_payment_collection` link. To stop declining, each
would, in its transaction: read the collection and its sessions, compare the new total with
`raw_amount`, and when it changed delete the sessions of the system provider (decline for other
providers or several sessions, as here) and update the collection (`updated_at` too), publishing
those events in the workflow's group, before `cart.updated`. Ported since 2026-12-04: see
[payment-refresh.md](payment-refresh.md); the scenario's step "add item with payment
collection" is now answered by rustdusa.

## What comes next: `POST /store/carts/:id/complete`

`completeCartWorkflow` locks the cart, validates items, payments (`validateCartPaymentsStep`:
skipped when the total is 0 or less; otherwise a collection with a session in `pending`,
`requires_more`, `authorized`, `captured` or `pending_authorization`, of a provider enabled in
the region), shipping and the tax country, creates the order from the cart (order module: order, items, shipping methods,
addresses, transactions), links it to the cart and the payment collection, reserves inventory,
sets the cart's `completed_at`, emits `order.placed`, and then `authorizePaymentSessionStep`:
`authorizePaymentSession` calls the provider's `authorizePayment` (system:
`{ data: {}, status: "authorized" }`), sets the session `authorized` with `authorized_at`, creates
the `payment` row (the session's amount, currency, provider, data) and then
`maybeUpdatePaymentCollection_` sets the collection's `authorized_amount` and `status`
(`authorized` when the authorized amount covers the amount). The system provider never captures
on its own (`capturePayment` returns `{ data: {} }` when the admin captures). The fixture's
completed cart shows the end state: collection `authorized`, amounts 50/0/0, one authorized
session with its payment.
