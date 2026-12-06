# Money on orders: credit lines, refunds, cancel (system provider)

How Medusa 2.23.1 writes an order's credit lines, refunds a payment and cancels an order, and
the refusals of the capture, the order's payment collections and the session authorization; what
rustdusa ports. Ported in `rust/app/src/admin/order_money.rs`; the capture and the collections'
successes stay in `admin/payment_writes.rs`. Checked by `scenarios/order-money.json` (six orders
made during the run, every write chained), the money steps of `scenarios/order-rest.json` and
`scenarios/payments-transfers.json`, and the recorded cases `zzzzzzzzz-order-money` (refusals on
the fixture's rows). Every fact below was seen on a plain Medusa (lab runs of the scenario:
answers, rows, events).

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/orders/[id]/{cancel,credit-lines,payment-sessions/authorize}/route.js`,
  `medusa/dist/api/admin/payments/[id]/{capture,refund}/route.js`,
  `medusa/dist/api/admin/payment-collections/**`, their `middlewares.js` and `validators.js`
- `framework/dist/zod/zod-helpers.js` (`zodValidator`, `formatError`)
- `core-flows/dist/order/workflows/{create-order-credit-lines,cancel-order}.js`,
  `order/workflows/payments/{create-order-refund-credit-lines,refund-captured-payments}.js`,
  `order/steps/{create-order-change,confirm-order-changes,cancel-orders}.js`,
  `order/workflows/create-order-change-actions.js`
- `core-flows/dist/payment/workflows/{capture-payment,refund-payment,refund-payments}.js`,
  `payment/steps/refund-payments.js`, `payment-collection/steps/
  {validate-payment-provider-in-region,validate-payment-sessions-deletable}.js`,
  `order/workflows/{mark-payment-collection-as-paid,delete-order-payment-collection}.js`,
  `reservation/steps/delete-reservations-by-line-items.js`
- `order/dist/services/order-module-service.js` (`confirmOrderChange_`, `applyOrderChanges_`,
  `cancel_`), `order/dist/utils/{apply-order-changes,calculate-order-change,
  base-repository-find}.js`, `order/dist/utils/actions/credit-line-add.js`
- `payment/dist/services/payment-module.js` (`capturePayment_`, `refundPayment`,
  `refundPayment_`, `maybeUpdatePaymentCollection_`)
- `inventory/dist/services/inventory-module.js` (`deleteReservationItemsByLineItem_`,
  `adjustInventoryLevelsForReservations_`)

## The validators (every route here)

`validateAndTransformBody` makes the zod object strict and answers `400 invalid_data`
`Invalid request: ` + at most three issues joined by `; `, in the schema's field order, the
unknown keys last (`Unrecognized fields: 'a, b'`). A missing field: `Field 'x' is required`; a
wrong type: `Expected type: 'number' for field 'x', got: '<value as a template literal prints
it>'` (`null` prints `null`); `.positive()` on 0 or less: `Value for field 'x' too small,
expected at least: '0'`. The query validator (`createSelectParams`, strict: `fields` alone; the
order routes also take `version`) runs after the body: `Unrecognized fields: 'limit'`. Both run
after the auth and RBAC middlewares. `POST /admin/orders/:id/cancel` has no body validator: a
body is ignored.

Schemas: capture `{ amount?: positive }`; refund `{ amount?: positive, refund_reason_id?,
note?, idempotency_key?: string(1..255) }`; credit line `{ amount: number, reference,
reference_id, metadata?: record | null }`; collection `{ order_id, amount: number }`; session
`{ provider_id, data?: record }`; mark as paid `{ order_id, provider_id? }`; authorize
`{ payment_session_id }`.

## A credit line version

`createOrderCreditLinesWorkflow` (the route), `createOrderRefundCreditLinesWorkflow` (refunds
and cancel): `createOrderChange` (`change_type: credit_line`, the version after the order's, **no
`created_by`**: none of the workflows passes one), `addOrderAction` (`CREDIT_LINE_ADD`,
`reference`, `reference_id`, `amount`, `details: {}`, `ordering` from its sequence),
`confirmOrderChanges` (no `confirmed_by`), which runs `applyOrderChanges_`:

- the order read by the module: items and shipping rows of its version, `summary`, `total`, the
  **credit lines of its version** and **every transaction** (not filtered by version);
- `calculateOrderChange`: the new line pushed after the copies (the body's `metadata` is never
  stored: the action does not carry it); the summary `getSummaryFromOrder` after
  `decorateCartTotals` again: `original_order_total` the old total, `current_order_total` and
  `accounting_total` the new one (credit lines taken off, a sum within the currency's epsilon
  counting as 0), `credit_line_total` **only this change's lines**, `paid_total`,
  `refunded_total` and `transaction_total` from the transactions, `pending_difference` the new
  total minus the transactions;
- the new version: `order_item` rows copied (`unit_price` from the line item, dates now),
  `order_shipping` rows copied with their own dates, the credit lines copied as new rows (their
  `metadata` kept) and the new one with `metadata: { created_in_version }`, a new summary, the
  order's `version`.

Events: `order-change.created`, `order-change-action.created`, `order-credit-line.created` per
line (copies first), `order-shipping.created`, `order-summary.created`, `order-item.created`,
`order-change.updated`, `order.order.updated`, `order-change-action.updated`.

Medusa inserts a version's credit lines in one batch: their ULIDs share a millisecond and their
id order is random, while every read (no ORDER BY) lists them in insertion order. rustdusa gives
the rows it writes monotonic ids (`ulid::Generator`), so id order and storage order agree, and the
reader (`store/orders.rs`, `credit_line_rows`) answers only when they do: a version Medusa wrote
is answered or forwarded depending on its random ids, both correct.

## `POST /admin/orders/:id/credit-lines`

The order (404 `Order id not found`), then `validateOrderCreditLinesStep` against the stored
summary's pending difference (five refusals, `invalid_data`). A **canceled order is not refused**.
Answered with the order (`query.graph`, the request's fields). rustdusa answers positive amounts
(a negative one raises the total: not checked).

## `POST /admin/payments/:id/refund`

`refundPaymentWorkflow`: the payment (404 `Payment id not found`), for an `amount` the captures
check (`You are not allowed to refund more than the captured amount`, past the epsilon), the
order of its collection, the order (`summary` read **before** the refund), the refund reason;
then the payment module: no `amount` means the payment's whole amount, refused past the captures
by the module (`You cannot refund more than what is captured on the payment.`); a `refund` row
(`pending`, then `succeeded`; `created_by` the user, `note`, `refund_reason_id`), the provider's
`{ data: {} }` written back (no change), the collection refreshed; `addOrderTransaction` of minus
the amount (reference `refund`, the refund's id) on the current version's summary; then, unless
the order owed more than the amount back (a negative pending difference), a credit line version
for the amount less what it owed, reference the reason's `label` and `code`, or
`payment_collection` and the order's first collection. Events: `payment.refunded` first,
`refund.created`, `refund.updated`, `payment-collection.updated`, `order-transaction.created`,
`order-summary.updated`, the version's. A canceled order makes the credit line workflow throw
after the refund: forwarded.

## `POST /admin/orders/:id/cancel`

`cancelOrderWorkflow`: 404, canceled (`invalid_data`), completed and fulfillments not canceled
(`not_allowed`). Then, in parallel: `refundCapturedPaymentsWorkflow` (for each captured payment,
captured minus refunded refunded through `refundPaymentsWorkflow`: the refund's `note` null, and
the transaction's `reference_id` is **the payment's id**, not the refund's), the reservations of
the line items soft deleted with the reserved stock given back (`locking.execute` on their
inventory items), `cancelPaymentStep` for payments with no capture (`canceled_at`, `data: {}`),
`order.canceled`; `reservation-item.deleted` (`{ id, order_id }`) per reservation; a credit line
version for what was refunded, **also for 0**; the collections `canceled`; the order `canceled`
with `canceled_at`. Answered with the order (`remoteQuery`). rustdusa answers one collection of at
most one payment and at most one reservation, with Medusa's in-memory locking.

## Refusals answered, successes left elsewhere

- Capture: 404 `Payment with id: <id> was not found`, `The payment: <id> has been canceled.`,
  `You cannot capture more than the authorized amount substracted by what is already captured.`
  (no amount means the whole amount); the capture is `payment_writes.rs`'s.
- Collections: create's 404 for a missing order; delete's and mark-as-paid's 404
  (`PaymentCollection id not found`) and status refusals; a new session's
  `validatePaymentSessionsDeletableStep` on a collection's one session (`can't be replaced
  because it has an authorized or captured payment`, `... because its status is
  pending_authorization`), after the region check, which is skipped for a collection with no
  cart or a completed one.
- Authorize: 404 for a missing session (whatever the order) and `not in pending_authorization
  status`: every session of the system provider, so its success stays Medusa's.

## Left to Medusa

Other providers, currencies Medusa writes with other than two decimals, amounts of more than two
decimals, refunds with an `idempotency_key` (replays), negative credit lines, several
collections, payments or reservations, a payment with provider `data`, a canceled payment's
refund, an order with tax lines, adjustments, returns, claims or exchanges in its shipping rows,
an active change, Redis locking for the cancel's inventory locks, relations in `fields` other
than the route's default set (the order reader's limit).
