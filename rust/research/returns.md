# Store returns, and the rest of the Store API

How Medusa 2.23.1 answers `POST /store/returns`, `GET /store/locales`, `POST /store/search`,
`POST /store/shipping-options/:id/calculate` and
`POST /store/payment-collections/:id/payment-sessions/:session_id`, and what rustdusa ports.
Ported in `rust/app/src/store/returns.rs`, `locales.rs`, `search.rs`, `shipping_calculate.rs`,
`payment_session_update.rs`; checked by the recorded cases `account-store-rest` and the
scenarios `returns.json` and `store-rest.json`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/store/returns/` (`route.js`, `middlewares.js`, `validators.js`,
  `query-config.js`), `store/locales/route.js`, `store/search/` (`route.js`, `middlewares.js`,
  `validators.js`), `store/shipping-options/[id]/calculate/route.js` and `middlewares.js`,
  `store/payment-collections/[id]/payment-sessions/[session_id]/route.js`
- `core-flows/dist/order/workflows/return/create-complete-return.js`,
  `order/steps/return/create-complete-return.js`, `receive-return.js`,
  `order/utils/order-validation.js`, `order/utils/validate-return-reason.js`,
  `fulfillment/workflows/create-return-fulfillment.js`,
  `fulfillment/workflows/calculate-shipping-options-prices.js`,
  `payment-collection/workflows/update-payment-session-client-data.js`, steps
  `validate-payment-session-update.js`, `update-payment-session.js`
- `order/dist/services/actions/create-return.js`, `order/dist/utils/base-repository-find.js`
  (the order's items are those of its current version)
- `fulfillment-manual/dist/services/manual-fulfillment.js`, `fulfillment/dist/services/
  fulfillment-provider.js`
- `payment/dist/services/payment-module.js` (`updatePaymentSession`), `providers/system.js`,
  `utils/dist/dal/mikro-orm/mikro-orm-repository.js` (`update`: `mergeObjectProperties`)
- `link-modules/dist/definitions/readonly/store-locale.js`
- `utils/dist/common/array-difference.js`
- Lab runs of the reference Medusa on a copy of the fixture (answers, rows and events).

## `POST /store/returns`

Unauthenticated on purpose (the order id is the secret). Middlewares: the publishable key,
`validateAndTransformBody(StorePostReturnsReqSchema)` (strict: an unknown key is a 400
`Unrecognized fields`), `validateAndTransformQuery(ReturnsParams, ...)`. Body:
`{ order_id: string min 1, items: [{ id, quantity >= 1, reason_id?, note? }], return_shipping:
{ option_id, price? }, note?, receive_now?, location_id? }`.

`createAndCompleteReturnOrderWorkflow`:
1. `useRemoteQueryStep` `orders` (`id, status, region_id, currency_code, total, item_total,
   items.*`), `throw_if_key_not_found` → `404 Order id not found: <id>`.
2. `createCompleteReturnValidationStep`: `throwIfOrderIsCancelled` (`400 Order with id <id> has
   been canceled.`), `throwIfItemsDoesNotExistsInOrder` (`400 Items with ids <ids> does not exist
   in order with id <id>.`, `arrayDifference` of the request's ids against the order's: a `Set`,
   so first-seen order without repeats), `validateReturnReasons` (only when an item has a truthy
   `reason_id`; the reasons are read with every item's `reason_id` as the `id` filter, nulls
   included; `400 Return reason with id <ids> does not exists.`, then for reasons with children
   `400 Cannot apply return reason with id <ids> to order with id <id>. Return reason has nested
   reasons.`, the ids in the order the query returns them).
3. The `setPricingContext` hook, then `useRemoteQueryStep` `shipping_options` for
   `return_shipping.option_id` with a calculated price, **not** `throw_if_key_not_found`: an
   unknown option makes the next transform throw a `TypeError` → `500 unknown_error`.
4. `createReturnFulfillmentWorkflow`: the stock location (the request's `location_id`, or the
   option's fulfillment set's location; neither → 400), the manual provider's
   `createReturnFulfillment` (`{ data: {}, labels: [] }`), a `fulfillment` row (no packed or
   shipped date, `requires_shipping` true, `created_by` null), its `fulfillment_address` (a copy
   of the location's address without its id, with the address's own dates) and one
   `fulfillment_item` per request item (`title` = the variant title or title, `sku`, `barcode`
   `""` when missing, no `inventory_item_id`).
5. `createCompleteReturnStep` → the order module's `createReturn`: a `return` (`requested`,
   `order_version` = the version before the change, `display_id` per order, `requested_at` from
   the step), `return_item` rows, an `order_shipping_method` (the option's name and price; `amount`
   is `return_shipping.price` when given, else the option's calculated amount) with its
   `order_shipping` row, then a `return_request` `order_change` with `RETURN_ITEM` and
   `SHIPPING_ADD` actions, confirmed at once: the order's `version` goes up by one, every item and
   shipping method is copied to the new version (`order_item` with `return_requested_quantity`,
   `order_shipping` rows), and a new `order_summary` row is written for that version.
6. `createRemoteLinkStep`: `return_fulfillment`.
7. `receiveReturnStep` when `receive_now`, then `order.return_requested` (and
   `order.return_received` with `receive_now`). The answer is `{ return }`: the order module's
   `Return` entity as MikroORM serializes it, with the `order` it loaded (the order's columns, its
   summary, its items with their `detail`, raw values) — whatever the identity map holds.

Events of a return Medusa accepts (lab run): the module events of every row above (fulfillment,
fulfillment address and item, the order's change, actions, items, shipping, summary, return and
return item; the shipping method and its first `order_shipping` row are published at once,
outside the workflow's group), `LinkReturnFulfillment.attached`, then `order.return_requested`.

### Medusa's behaviour kept (and why the success path is not ported)

- A refusal after step 4 leaves rows behind. A return of an item not fulfilled yet answers
  `400 Cannot request to return more items than what was fulfilled for item <id>.` but keeps the
  return fulfillment (canceled by the compensation), its address and items, and the
  `order_shipping_method` and `order_shipping` the order module created before confirming the
  change (with their events).
- `receive_now` receives `order.items` (every item of the order, with its full quantity), not the
  request's items, so it fails (`Cannot receive more items than what was requested to be returned
  for item <id>.`) unless every item is being returned in full; it fails after the return and its
  confirmed order change were written, and those stay (the order's version is bumped twice).
- The answer is an ORM serialization of loaded entities, and the change runs the order module's
  action engine and totals (`decorateOrderTotals`), which rustdusa has not ported (the order's own
  reads with totals are the next unit in `HANDOFF.md`).

### Ported

The refusals before any write, which read and write nothing: the missing order, items not in the
order, an unknown reason, a reason with children. The order's items are the `order_item` rows of
the order's current `version` (not deleted) whose line item is live. Left to Medusa: a canceled
or draft order, an item id found only in another version of the order, an item without a
`reason_id` beside one with it, reasons with deleted children, several reasons with children (the
order of the message), any body the validator might refuse (unknown keys included), any query
string, and every request that gets past these checks.

## `GET /store/locales`

`query.graph({ entity: "store", fields: ["supported_locales.*", "supported_locales.locale.*"],
pagination: { take: 1 } })`, then `{ locales: store?.supported_locales.map(l => ({ code:
l.locale_code, name: l.locale.name })) }`. No store → `{}`. The locale is a read-only link from
`store_locale.locale_code` to the translation module's `locale.code`; a supported locale whose
locale is missing makes the route throw (500). No query validation: query parameters are ignored
(the `applyLocale` middleware takes `?locale=` for translations).

Ported: one live store with no supported locale (`{"locales":[]}`) or exactly one whose code names
one live locale. Several (no `ORDER BY` in the ORM's load), several stores, and any query string
go to Medusa.

## `POST /store/search`

`authenticate("customer", ["session", "bearer"], { allowUnauthenticated: true })` (never refuses:
`requireMfa` is false when unauthenticated requests are allowed), then
`validateAndTransformBody(StoreSearch)`: one `StoreSearchQuery` (strict: `entity` non-empty,
`fields`, `filters` — a recursive record of scalars, scalar lists, strict operator maps, nested
filters or lists of them —, `pagination` with `take` up to 100, `search_options`) or
`{ queries: [1..20 of them] }`. The route then needs the Search Module (installed by default in
2.23; without it `400 not_allowed The Search Module is not installed...`), and an index the store
opted in with its own `configureStoreSearch` middleware. A plain Medusa opts in none, so every
valid body answers `404 No search index named "<entity of the first query>"` (each query's async
callback throws before awaiting, so `Promise.all` rejects with the first), with a log warning.

Ported: that 404 for bodies the validator in `search.rs` is sure of; everything else (and a query
string, a session cookie) goes to Medusa. A store that exposes indexes sets
`RUSTDUSA_STORE_SEARCH=off`.

## `POST /store/shipping-options/:id/calculate`

`validateAndTransformQuery(..., retrieveTransformQueryConfig)` then
`validateAndTransformBody(StoreCalculateShippingOptionPrice)` (`cart_id`, `data?`; strict).
`calculateShippingOptionsPricesWorkflow` reads the option, the cart
(`cartFieldsForCalculateShippingOptionsPrices`), the option's location, then calls the provider's
`calculatePrice`. The manual provider throws `Error("Manual fulfillment does not support price
calculation")`; a missing cart throws a `TypeError` in the transform; a missing option gets no
price and the route then throws on `shippingOption.calculated_price`. Each is
`500 {"code":"unknown_error","type":"unknown_error","message":"An unknown error occurred."}`,
nothing written. Deterministic, so ported for options that do not exist or whose provider is
`manual_manual`; other providers may calculate and go to Medusa.

## `POST /store/payment-collections/:id/payment-sessions/:session_id`

`validateAndTransformBody(StoreUpdatePaymentSession)` (`{ client_data: record }`, strict),
`validateAndTransformQuery(StoreGetPaymentCollectionParams, retrievePaymentCollectionTransformQueryConfig)`.
`updatePaymentSessionClientDataWorkflow`: the session by id (soft-deleted excluded); missing or of
another collection → `404 Payment session with id: <session> was not found in payment collection
<collection>`; status not `pending`, `requires_more` or `error` → `400 not_allowed Payment session
with id: <id> can't be updated because its status is <status>`. Then `updatePaymentSession({ id,
amount, currency_code, data: { ...data, client: client_data } })`: the provider's `updatePayment`
(system: `{ data: {} }`), then the internal update with `{ amount, currency_code, data:
providerData.data, status: undefined ?? providerData.status ?? session.status, metadata:
undefined }`. The repository's `update` assigns with `mergeObjectProperties: true`, so `data`
becomes `{ ...old, ...{} }`, the old value (the client data is dropped), and `metadata` becomes
`NULL`. With a change (a session's `{}` metadata, as every session starts), `updated_at` moves and
`payment.payment-session.updated` is published (a module event in the workflow's group); once
`metadata` is `NULL` the update changes nothing, writes nothing and publishes nothing (lab: two
updates in a row, one event). The answer is `refetchPaymentCollection` with the fields.

Ported: both refusals, and the update of a system provider session with `metadata` `{}` or
`NULL`, a lower-case currency and an amount a JavaScript number holds, for an anonymous request
without `fields`. With `fields=id,payment_sessions.data` Medusa writes each session as
`{"data":...,"id":...}` (the ORM loads the key and serializes it after the asked fields) while
the generic reader writes only `{"data":...}`: found by `scenarios/store-rest.json`, so requests
with `fields` go to Medusa. The same reader serves `POST .../payment-sessions` (create) with
`fields`; that route may have the same gap (not checked here).
