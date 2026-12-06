# Admin payment writes and order transfers (system provider)

How Medusa 2.23.1 captures payments, manages an order's payment collections and runs order
transfers from the Admin and Store APIs, and what rustdusa ports. Ported in
`rust/app/src/admin/payment_writes.rs` and `rust/app/src/order_transfers.rs`; checked by
`scenarios/payments-transfers.json` and the recorded cases `zzzzzzz-payments-transfers`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/payments/[id]/{capture,refund}/route.js`, `payments/middlewares.js`,
  `validators.js`, `helpers.js` (`refetchPayment`)
- `medusa/dist/api/admin/payment-collections/` (`route.js`, `[id]/route.js`,
  `[id]/mark-as-paid/route.js`, `[id]/payment-sessions/route.js`, `middlewares.js`,
  `validators.js`, `query-config.js`)
- `medusa/dist/api/admin/orders/[id]/{transfer,transfer/cancel,transfer/guest,credit-lines,
  payment-sessions/authorize}/route.js`; `medusa/dist/api/store/orders/[id]/transfer/*`
- `core-flows/dist/payment/workflows/{capture-payment,refund-payment,
  authorize-payment-session-for-order}.js`; `order/workflows/{create-order-payment-collection,
  delete-order-payment-collection,mark-payment-collection-as-paid,create-order-credit-lines}.js`;
  `order/workflows/transfer/*.js`; `order/steps/{add-order-transaction,create-order-change,
  update-order-changes,delete-order-changes,decline-order-change,confirm-order-changes}.js`;
  `payment-collection/workflows/create-payment-session.js`
- `payment/dist/services/payment-module.js` (`capturePayment`, `capturePayment_`,
  `capturePaymentFromProvider_`, `refundPayment`, `maybeUpdatePaymentCollection_`),
  `providers/system.js`
- `order/dist/services/order-module-service.js` (`addOrderTransactions_`,
  `updateOrderPaidRefundableAmount_`, `createOrderChange_`, `addOrderAction_`,
  `declineOrderChange_`, `confirmOrderChange_`, `getAndValidateOrderChange_`)
- The rows, answers and event log Medusa left while running the scenario (ground truth).

## `POST /admin/payments/:id/capture` (`{ amount? }`, strict, positive)

`capturePaymentWorkflow`:
1. `capturePayment`: the payment (404 when missing). Canceled → 400. Already `captured_at` → no
   capture at all (`isFullyCaptured`), nothing else in the module but step 3.
2. No `amount` → **the payment's whole amount**, not what is left: a second capture without an
   amount after a partial one is a 400 (`You cannot capture more than the authorized amount
   substracted by what is already captured.`). Kept. The row is locked, the captures summed;
   `amount > authorized - captured` (both rounded to the currency's `Intl` digits) → 400.
   A `capture` row (`amount`, raw, `created_by` the user). The provider answers `{ data: {} }`;
   the payment is updated with that data and, once fully captured, `captured_at`: an update that
   changes nothing writes nothing (a partial capture of a payment whose `data` is `{}` leaves the
   row and publishes no `payment.payment.updated`).
3. `maybeUpdatePaymentCollection_`: authorized = sum of the `authorized` sessions' amounts,
   captured and refunded = sums over the live payments' live captures and refunds; status
   `not_paid` (no session), `awaiting`, `authorized`/`partially_authorized`, `completed` (captured
   ≥ amount, with `completed_at` now). Always updated, always `payment-collection.updated`.
4. The collection's order (`order_payment_collection`): for each capture without an
   `order_transaction` (`reference: capture`), one at the order's version with amount
   `input.amount ?? capture.raw_amount` (an older capture without a transaction would get this
   request's amount; rustdusa declines that case). `addOrderTransactions_` then updates the
   summary of that version: `paid_total` (or `refunded_total` for a negative amount) and
   `transaction_total` move by the amount, `pending_difference` the other way; the other keys
   are kept as stored. The jsonb numbers are written as JavaScript numbers (`17.5`, `20`).
5. Events, one group, the workflow's first: `payment.captured {id}`, `payment.capture.created`,
   [`payment.payment.updated`], `payment.payment-collection.updated`,
   `order.order-transaction.created`, `order.order-summary.updated`.

Answer: `refetchPayment` with the retrieve fields, as `GET /admin/payments/:id`.

## Payment collections of an order

- `POST /admin/payment-collections` (`{ order_id, amount }`, strict): the order read with
  `query.graph` (404 when missing); a collection (`not_paid`, the order's currency lower-cased,
  the body's amount; `authorized/captured/refunded_amount` **null**, not 0) and the
  `order_payment_collection` link. Events: `payment.payment-collection.created`,
  `LinkOrderPaymentCollection.attached`. Answer: `refetchEntity` with the fields (defaults `id`,
  `currency_code`, `amount`, `status`, the three amounts, `*payment_sessions`, `*payments`).
  There is no `GET` for a collection in the Admin API.
- `DELETE /admin/payment-collections/:id`: status must be `not_paid` (400 otherwise; 404 when
  missing), then `removeRemoteLinkStep({ payment: { payment_collection_id } })`, which is
  `remoteLink.delete`: the link rows soft deleted, and the deletion cascades to the collection
  and its sessions (soft deleted). Events: `LinkOrderPaymentCollection.detached`,
  `payment.payment-collection.deleted`, `payment.payment-session.deleted` per session. Answer
  `{ id, object: "payment-collection", deleted: true }`.
- `POST /admin/payment-collections/:id/payment-sessions` (`{ provider_id, data? }`, strict):
  `createPaymentSessionsWorkflow` with no customer. `validatePaymentProviderInRegionStep` is
  skipped for a collection with no cart; the previous sessions are checked deletable and hard
  deleted; a `pending` session with the collection's amount. As the store route otherwise
  (`research/payments.md`).
- `POST /admin/payment-collections/:id/mark-as-paid` (`{ order_id, provider_id? }`, strict; the
  route passes `req.body` and the workflow never reads `order_id`): the collection must be
  `not_paid`; a session (`data: {}`), `authorizePaymentSessionStep` (session `authorized`, a
  `payment`, the collection `authorized`), then `capturePaymentWorkflow` for the collection's
  amount. Events: `payment.captured` first, then `payment-session.created`, `payment.created`,
  `payment-session.updated`, `payment-collection.updated`, `capture.created`, `payment.updated`,
  `payment-collection.updated`, `order-transaction.created`, `order-summary.updated`.
- The reader quirk: in Medusa's answer a session's payment read in full carries
  `payment_session_id` after `deleted_at`, which the generic reader leaves out under the session.
  `payment_writes.rs` adds it back, as `store/orders.rs` does for an order's payments.

## Order transfers

- Request (`requestOrderTransferWorkflow`; admin `{ customer_id, description?, internal_note?,
  update_order_email? }`, store `{ description?, update_order_email? }` with the logged-in
  customer): the order (404) not `canceled`, the customer (404) with an account and not already
  the order's; `createOrderChange` refuses an order with an active (`pending`/`requested`) change.
  The change: `change_type: transfer`, `version: order.version + 1`, `created_by` and
  `requested_by` the actor, `requested_at`, `status: requested`, `description`, `internal_note`
  (null from the store). The action: `TRANSFER_CUSTOMER`, `reference: customer`, `reference_id`
  the customer, `details { token: randomUUID(), original_email: order.email, new_email? }`,
  `applied: false`, `ordering` from its sequence. Events: `order.transfer_requested
  { id, order_change_id }` first, then `order-change.created`, `order-change-action.created`,
  `order-change.updated`. The order itself does not change.
- Cancel (`cancelOrderTransferRequestWorkflow`): the order not `canceled_at`; the first active
  change (any type: Medusa would delete a return's change too; rustdusa answers only a transfer);
  a customer must be the action's `reference_id`. `softDeleteOrderChanges`: the change and its
  action soft deleted. Events: `order-change.deleted`, `order-change-action.deleted`.
- Decline (store, `{ token }`, no customer): the workflow reads the order's `declined_at` (which
  does not exist) and checks `canceled_at`, so a canceled order is never refused (kept); the
  token must be the action's; the change `declined` with `declined_at`. Event:
  `order-change.updated`.
- Answers: the admin routes read the order with `remoteQuery`/`query.graph` (admin retrieve
  fields, no `payment_status`); the store routes with `getOrderDetailWorkflow` (store retrieve
  fields, drafts not filtered). The order's rows do not change, so rustdusa reads the answer
  before the write and forwards the request untouched when the order reader declines it.

## What stays with Medusa (and why)

- `POST /admin/payments/:id/refund`: the workflow ends with `createOrderRefundCreditLinesWorkflow`
  whenever the refund exceeds what the order owes (always for a paid order): a credit line through
  a **confirmed** order change, which applies the change (new order version, items, shipping and
  summary copied). That belongs to the order changes unit.
- `POST /admin/orders/:id/credit-lines`: a confirmed order change as well.
- `POST /store/orders/:id/transfer/accept`, `POST /admin/orders/:id/transfer/guest`: they confirm
  the transfer change (`confirmOrderChanges`).
- `POST /admin/orders/:id/payment-sessions/authorize`: requires a session in
  `pending_authorization`; the system provider's sessions are `pending`, so with it every call is
  a 400. Nothing to port until another provider is.
- Everything outside the checked shapes: other providers, amounts with more than two decimals or
  in currencies `Intl` writes with other digits, payments with `data`, several sessions or links,
  collections of a cart, an active change of another type, unknown body keys (the transfer
  validators strip them; rustdusa forwards), `version` in the admin query, session cookies.

Scenario notes: the transfer token is random on both sides (`opaque_patterns` in the scenario);
the shipping options step asks only for `id`, since Medusa's `complete-cart` bookkeeping rows
(not compared) name the shipping profile and change which ids the checker counts as created.
