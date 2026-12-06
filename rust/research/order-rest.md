# The order routes left: deliveries, fulfillment cancels, standalone fulfillments, transfers

How Medusa 2.23.1 answers the order routes the lifecycle, fulfillment, payment, transfer and edit
units left, and what rustdusa ports. Ported in `rust/app/src/admin/order_rest.rs` on the helpers
of `admin/fulfillments.rs` (`versioned`, `apply_new_version`, now with `Counter::Delivered` and
`Counter::Unfulfilled`, and `versioned_with` for the confirmation of a requested change). Checked
by `scenarios/order-rest.json` (twelve orders made during the run, every write chained) and the
recorded cases `zzzzzzzz-order-rest` (refusals and what goes to Medusa on the fixture's rows).
Every fact below was seen on a plain Medusa (two lab runs of the scenario, answers, rows, events).

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/orders/[id]/{cancel,credit-lines,shipping-options,payment-sessions,
  transfer/guest}/route.js`, `fulfillments/[fulfillment_id]/{cancel,mark-as-delivered}/route.js`,
  `middlewares.js`, `validators.js`; `medusa/dist/api/admin/fulfillments/*`;
  `medusa/dist/api/admin/payments/[id]/refund/route.js`; `medusa/dist/api/store/orders/[id]/
  transfer/accept/route.js`; `medusa/dist/api/admin/order-edits/[id]/shipping-method/**`
- `core-flows/dist/order/workflows/{mark-order-fulfillment-as-delivered,cancel-order-fulfillment,
  cancel-order,create-order-credit-lines,list-shipping-options-for-order}.js`,
  `order/workflows/transfer/{transfer-order-to-guest,accept-order-transfer}.js`,
  `order/workflows/order-edit/{create,update,remove}-order-edit-shipping-method.js`,
  `order/workflows/payments/create-order-refund-credit-lines.js`
- `core-flows/dist/fulfillment/workflows/{create-fulfillment,create-shipment,cancel-fulfillment,
  mark-fulfillment-as-delivered,update-fulfillment}.js`, `fulfillment/steps/validate-shipment.js`
- `core-flows/dist/payment/workflows/{refund-payment,authorize-payment-session-for-order}.js`
- `core-flows/dist/cart/steps/find-or-create-customer.js`, `reservation/steps/*`,
  `inventory/steps/adjust-inventory-levels.js`
- `fulfillment/dist/services/fulfillment-module-service.js` (`createFulfillment`,
  `updateFulfillment_`, `cancelFulfillment`, `canCancelFulfillmentOrThrow`),
  `fulfillment-manual/dist/services/manual-fulfillment.js`
- `order/dist/services/actions/{register-delivery,cancel-fulfillment}.js`,
  `order/dist/utils/actions/{deliver-item,cancel-item-fulfillment,transfer-customer}.js`
- `inventory/dist/services/inventory-module.js` (`createReservationItems_`, `adjustInventory_`)

## Standalone fulfillments (`/admin/fulfillments`)

Answers: `refetchFulfillment`, a remote query of `fulfillments` with the request's `fields`
(`retrieveTransformQueryConfig`: the columns, `order`, `*delivery_address`, `*items`, `*labels`).
The bare `order` of the defaults names a link alias: the query drops it and the answer has no
`order` key. Items and labels are read with no ORDER BY.

- `POST /admin/fulfillments`: the body's required keys are `location_id`, `provider_id`,
  `delivery_address` (strict `AddressPayload`), `items`, `labels`, `order_id`, `data` and
  `metadata` (both nullable, not optional). The stock location is read first (a 404 when
  missing). `createFulfillment` creates the address (dated now, unlike the order route's copy),
  the fulfillment (`packed_at` null unless given, `created_by` the user, `order_id` dropped: no
  column), its labels and items in one flush, then writes the provider's answer back: the manual
  provider returns `{ data: {}, labels: [] }`, so `data` becomes `{}` and the empty label list
  changes nothing. Events: `fulfillment-address.created`, `fulfillment.created`,
  `fulfillment-label.created`, `fulfillment-item.created`, `fulfillment.updated`; no workflow
  event.
- `POST /admin/fulfillments/:id/shipment` (`{ labels }`): `validateShipmentStep` refuses
  `Shipment has already been created`, `Cannot create shipment for a canceled fulfillment`,
  `Cannot create shipment without a Shipping Option` (400 `not_allowed`); a missing fulfillment
  is `404 Fulfillment with id: <id> was not found`. `updateFulfillment` sets `shipped_at`,
  `marked_shipped_by` and the labels, which **replace** the collection: the old labels are deleted
  for good. Events: `fulfillment-label.created`, `fulfillment.updated`, `fulfillment-label.deleted`.
  No order change (unlike the order route).
- `POST /admin/fulfillments/:id/cancel` (no body validator): `canCancelFulfillmentOrThrow`
  (`Fulfillment with id <id> already shipped` / `already delivered`, 400 `invalid_data`), then,
  when not canceled yet, the provider's cancel and `canceled_at`, `fulfillment.updated`. A
  second cancel writes nothing and answers the same.

Answered: the manual provider, at most one item and one label in the body and on the fulfillment,
`fields` on the fulfillment's columns, address, items and labels; for a create, a live location
and shipping option, the dates absent or `null`, whole item quantities.

## Delivering a fulfillment of an order

`markOrderFulfillmentAsDeliveredWorkflow`: the fulfillment read (`404 Fulfillment id not found`),
then the order (`404 Order id not found`); the order's fields hold no `status`, so a canceled
order is **not** refused. A fulfillment not linked to the order: `400 Fulfillment with id <id>
not found in the order`. Under the order's lock (`acquireLockStep`, 2 s, 10 s) the fulfillment
workflow takes the fulfillment's own lock, refuses `Cannot deliver an already canceled
fulfillment` and `Fulfillment has already been marked delivered`, and sets `delivered_at`. Then
`registerDelivery` (after the lock is released): a change with no `change_type` and **no
`created_by`**, one `DELIVER_ITEM` per line item (`reference: "fulfillment"`, the quantity the
fulfillment item's divided by the inventory item's required quantity: a big number, written as
the string `"1"`), confirmed and applied as a new version. A delivery does not need a shipment.
Events: `delivery.created` (`{ id, no_notification }`, the flag only when given),
`fulfillment.updated`, and the change's three. rustdusa takes both locks with
`locking::hold` (ADR-020), in Medusa's order, around its one transaction.

## Canceling a fulfillment of an order

`cancelOrderFulfillmentWorkflow`: the order read (404), then `cancel-fulfillment-validate-order`:
a canceled order (`Order with id <id> has been canceled.`), a fulfillment not the order's
(`... not found in the order`), a canceled one (`The fulfillment is already canceled`,
`not_allowed`), a shipped one (`The fulfillment has already been shipped. Shipped fulfillments
cannot be canceled`). A delivered fulfillment passes these checks and fails at the last step,
compensated (`already delivered`): Medusa's. Then:

1. `adjustInventoryLevelsStep`: the stock at the fulfillment's location back up.
2. In parallel: the order module's `cancelFulfillment` (a change with no `created_by`, one
   `CANCEL_ITEM_FULFILLMENT` per line item, quantity `"1"`-style strings, applied as a new
   version that takes the fulfilled quantity back), the reservations (the line item's live
   reservation of that inventory item raised by the quantity, or a new one when the fulfillment
   used it up: `allow_backorder` the variant's, no description or `created_by`), and
   `order.fulfillment_canceled` (`{ order_id, fulfillment_id, no_notification }`).
3. `inventory-level.updated` and `reservation-item.created` / `.updated` with the order id.
4. Last, the fulfillment's `cancelFulfillment`: `canceled_at`.

The inventory steps hold `locking.execute` on the inventory items: rustdusa answers only with
Medusa's in-memory locking (as the reservation routes).

## Transfers that confirm their change

- `POST /admin/orders/:id/transfer/guest` (`{ email, description?, internal_note? }`): the order
  read (404), `findOrCreateCustomerStep` with the email (`validateEmail` lower-cases it; a
  customer listed by that exact email, or a guest created), then the checks in order: a canceled
  order, `Order: <id> already belongs to customer: <customer>`, `Cannot transfer order: <id> to
  registered customer account: <email>. Only guest customers are allowed.` A `transfer` change
  made and confirmed by the user, one `TRANSFER_CUSTOMER` action (`reference: "customer"`,
  `details: { original_email, new_email }`), applied: the order's `customer_id` and `email` move,
  at a new version (items, shipping rows and summary copied as for fulfillments). No workflow
  event; the module's: `customer.customer.created` (when created), the change and action
  created, `order-shipping.created`, `order-summary.created`, `order-item.created`, the change
  updated, `order.order.updated`, the action updated. A refusal after a customer was created
  deletes it (compensation): rustdusa answers refusals only for an existing customer.
- `POST /store/orders/:id/transfer/accept` (`{ token }`, a publishable key, no customer token):
  the order (404), its `requested` change (`Order <id> does not have an order transfer
  request.` when none or not a transfer), the token (`Invalid token.`, `not_allowed`), then the
  change confirmed with no `confirmed_by`, the action applied, the order moved to the action's
  customer (and its `new_email` when the request asked for it) at a new version. Same module
  events as the guest transfer, without the creations. Answered with `getOrderDetailWorkflow`
  and the store's fields.

## Refusals only

- `POST /admin/orders/:id/cancel` (no body validator): 404, `Order with id <id> has been
  canceled.`, `Cannot cancel a completed order. Please use the return process to handle refunds
  or exchanges.` (`not_allowed`), `All fulfillments must be canceled before canceling an order`.
  Canceling cancels the payments, deletes the reservations, sets the collections `canceled` and
  adds a refund credit line **even for 0** (a version with an `order_credit_line`): Medusa's.
- `POST /admin/orders/:id/credit-lines`: 404 and `validateOrderCreditLinesStep`'s five refusals
  against the summary's pending difference. A canceled order is **not** refused (a credit line
  on a canceled order is written). The credit line (new totals): Medusa's.
- `POST /admin/payments/:id/refund`: `404 Payment id not found` and, for an `amount`, the
  captured-amount check (`You are not allowed to refund more than the captured amount`, within
  the currency's epsilon: rustdusa answers when past by 1 or more). A refund without `amount`
  refunds the payment's amount and is refused later by the payment module (`You cannot refund
  more than what is captured on the payment.`): Medusa's, as every refund (a transaction and a
  credit line version).
- `POST /admin/orders/:id/payment-sessions/authorize`: the session read first, whatever the order
  (`404 PaymentSession id not found`), then `Payment session <id> is not in
  pending_authorization status` (`not_allowed`): every session of the system provider.
- `GET /admin/orders/:id/shipping-options`: the 404 of a missing order. The list (options of the
  sales channel's locations, priced, with `insufficient_inventory`): Medusa's.
- Order edit shipping methods: the add workflow reads the order (404) and **never runs its
  validation step**: without an active change it fails with a 500. The update reads the order
  (404), then needs an active change (400); `custom_amount: null` reads the action before
  validating. The removal reads no order: no active change is a 400 even for a missing order. A
  missing action or one that is not `SHIPPING_ADD` is a plain `Error`: a 500. Only the 404s and
  400s are answered.

## Quirks kept

- The delivery's workflow reads no `status`: a canceled order's fulfillment can be delivered.
- A standalone shipment replaces the fulfillment's labels; the create's labels survive the
  provider's empty list.
- The standalone fulfillment address is dated now; the order route's copy keeps the order
  address's dates.
- The order edit shipping method's add has no validation step.
