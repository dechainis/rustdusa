# Draft orders in full, and the order update's refusals

Batch 7, slot 6. What Medusa 2.23.1 does for the draft order routes past their refusals and for
`POST /admin/orders/:id`, and what rustdusa answers. Ported in `rust/app/src/admin/drafts.rs`
(the zod schemas, the update and the conversion), `admin/draft_order_writes.rs` (the routes),
`admin/draft_orders.rs` (the read and delete refusals) and `admin/order_lifecycle.rs` (the order
update, archive and complete refusals). Checked by the recorded cases `zzzzzzzzz-drafts` and
`scenarios/drafts-full.json` (and `scenarios/draft-order-writes.json`, whose conversion and last
update Rust now answers). Earlier notes: [draft-orders.md](draft-orders.md),
[draft-order-writes.md](draft-order-writes.md), [order-lifecycle.md](order-lifecycle.md).

Sources (under `node_modules/@medusajs/`): `framework/dist/zod/zod-helpers.js` (`zodValidator`,
`formatError`), `medusa/dist/api/admin/draft-orders/{validators,middlewares,route,[id]/route,
[id]/convert-to-order/route}.js`, `medusa/dist/api/admin/orders/{validators,middlewares,
[id]/route}.js`, `medusa/dist/api/utils/common-validators/common.js` (`AddressPayload`),
`core-flows/dist/draft-order/workflows/{update-draft-order,convert-draft-order,
delete-draft-order}.js`, `core-flows/dist/order/workflows/{create-order,update-order,
update-tax-lines,archive-orders,complete-orders}.js`, `core-flows/dist/order/steps/
set-tax-lines-for-items.js`, `core-flows/dist/tax/steps/get-item-tax-lines.js`,
`core-flows/dist/cart/steps/reserve-inventory.js`, `core-flows/dist/common/steps/emit-event.js`,
`order/dist/services/order-module-service.js` (`updateOrders_`, `registerOrderChange_`,
`previewOrderChange`, `archive_`, `completeOrder_`), `utils/dist/common/is-email.js`.

## The zod 400s

`validateAndTransformBody(schema)` runs `zodValidator`: the schema is made strict at the top
level only (`schema.strict()`); a nested object is strict only when its own schema says so
(`AddressPayload` is). The issues come in zod's order: the shape's keys in definition order (a
nested object's issues where its key is), a strict object's `unrecognized_keys` after its fields;
at most three, `Invalid request: ` and the messages joined by `; `:

- a missing required field: `Field '<path>' is required` (the path joined by `, `:
  `items, 0, quantity`);
- a wrong type: `Expected type: '<string|number|boolean|record>' for field '<path>', got:
  '<value>'`, the value as a template literal prints it (`null`, `[object Object]`, the string
  itself). Below an array the formatter cannot read the value back (`getValueFromBody` walks the
  path with `isObject`, which an array fails), so a wrong type there is written
  `Field 'items, 1, title' is required` or `Field 'promo_codes, 0' is required` (recorded);
- unknown keys: `Unrecognized fields: 'a, b'` (the body's order);
- `AdminAddDraftOrderItems`' refinement, run only when the items parsed:
  `Items must have either a variant_id or a title` (an empty string is not one).

Written only for those; an array given where a string, number, record or object is expected
(how it prints was not checked) and the like go to Medusa (`zod::Check::Unknown`). The body 400 comes after the
token and before the query: a request with a bad body and an unknown query key is the body's 400.

## `POST /admin/orders/:id`

After the body (`AdminUpdateOrder`: `email`, the two addresses, `locale` nullish, `metadata`
nullish) and the query (`fields`, `version`), `updateOrderWorkflow` reads the order with
`useQueryGraphStep` (`404 Order id not found: <id>`), then `updateOrderValidationStep`:

1. `Order with id <id> has been canceled.` for a canceled order;
2. `Country code cannot be changed` when an address's `country_code` is given (truthy) and differs
   from the stored address's (an order with no such address always differs);
3. `validateEmail` on a truthy email: `The email is not valid` when `EMAIL_REGEX` fails on its
   lower-cased form.

Answered: all three, and the 404, with a query of `fields` alone. The email check is answered for
an email the regex surely refuses (no `@`, or no dot and no `[` after the last `@`; recorded with
`a@b`) and for one `plain_email` takes; anything between goes to Medusa. The success stays as [order-lifecycle.md](order-lifecycle.md) says (email, metadata).

`POST /admin/orders/:id/archive` and `/complete`: the module lists the order (none when missing)
and then updates it by id, so a missing order is `404 Order with id "<id>" not found`; `archive_`
refuses every status but completed, canceled and draft (`Orders <id> are completed, canceled, or in
draft and cannot be archived`, Medusa's inverted message), `completeOrder_` a canceled order
(`Orders <id> are canceled and cannot be completed`). `AdminCompleteOrder` is
`WithAdditionalData(z.object({}))`: an unknown key is its 400. All answered.

## Reading and deleting a draft

- `GET /admin/draft-orders/:id`: `createSelectParams()` made strict, so one unknown query key is
  `400 Invalid request: Unrecognized fields: '<key>'` (several are listed in the query's order,
  which rustdusa does not keep: Medusa's); a missing order or one that is not a draft is
  `getOrderDetailWorkflow`'s `404 Order id not found: <id>`.
- `DELETE /admin/draft-orders/:id`: no query validation (a query is ignored);
  `useQueryGraphStep`'s 404 for a missing order; for an order that is not a draft (status other
  than `draft` or `is_draft_order` false) `validate-draft-orders` throws a plain `Error`, which
  Medusa answers as its generic `500 unknown_error`. Both answered.

## `POST /admin/draft-orders/:id` (`updateDraftOrderWorkflow`)

Lock on the order, `useRemoteQueryStep` (404), `validateDraftOrderStep` (400), then
`updateOrders([{ id, ...input }])` with the addresses merged over the stored ones. The module's
internal service merges `metadata` (`""` removes a key) and publishes `order.order.updated` when
something changed. Then one `update_order` change per property, in the order shipping address,
billing address, `customer_id`, `email`, `sales_channel_id`, `metadata` (when truthy), `locale`
(when it differs): `details.new` is the *updated order's* value (the merged metadata, unlike the
order update, which records the input), `old` the stored one; no `validateEmail`, no customer
found or created. With an address the calculated shipping prices and the tax lines are refreshed,
with a new locale the translations. `order.updated`, then `previewOrderChangeStep` (read, its
result dropped: the route answers `query.graph` of the order with the request's fields).

Answered: one of `email`, `customer_id`, `sales_channel_id` (non-empty strings) or `metadata` (a
non-empty object), different from the stored value, on a `draft` with no active change (the
preview is then the order itself: nothing that can throw), whose answer the order reader reads
(checked before writing). Left to Medusa: addresses, `locale`, `metadata: null` or `{}`, a value
equal to the stored one (Medusa still records a change), an active change, and several changed
properties at once: `registerOrderChange_` creates the changes and their actions in one call, and
which action gets which `ordering` against which id differs between runs (seen on the scenario:
customer and metadata swapped their orderings on one run of two). The same applies to the order
update's email-plus-metadata body in `order_lifecycle.rs` (answered there since batch 4, not
changed here: to look at).

## `POST /admin/draft-orders/:id/convert-to-order` (`convertDraftOrderWorkflow`)

Lock, read (404), `validateDraftOrderStep` (400), `updateOrderTaxLinesWorkflow` on the whole
order, the items' reservations, `updateOrders({ status: "pending", is_draft_order: false })`,
`order.placed` (priority critical). The tax step computes nothing without items and methods
(`getItemTaxLinesStep` asks the provider only for a non-empty list; `setOrderTaxLinesForItemsStep`
with no lines is a no-op), `reserveInventoryStep` returns early with no items, and an
`emitEventStep` with an empty list emits nothing.

Answered: a draft with no line item and no shipping method (`order.order.updated` and
`order.placed`, the answer `{ order }` read with the request's fields). Left to Medusa: a draft
with items or shipping methods (tax lines from the tax provider, reservations).

## `POST /admin/draft-orders` (`createOrderWorkflow`): left to Medusa

The route fills `currency_code` from the region and `email` from the customer, takes an address
id or payload, then `createOrderWorkflow`:

1. `parallelize(findSalesChannelStep, findOneOrAnyRegionStep, findOrCreateCustomerStep)`;
2. the pricing hook, the customer's groups, the variants with or without calculated prices,
   `confirmVariantInventoryWorkflow`, the line items (`prepareLineItemData`),
   `validateLineItemPricesStep`, translations;
3. `createOrdersStep` (order, summary, items, addresses, display id from the sequence),
   `updateOrderTaxLinesWorkflow`, the promotions' adjustments, `order.created` (?)...

Is the result deterministic? On success, yes: the three parallel steps are independent (none
reads what another writes), so the rows written and the set of events are the same whatever the
order they run in; the scenario diff compares events as a set. On failure, no: the steps run
concurrently and `findOrCreateCustomerStep` may create a customer (an email with no customer)
before the region step fails, or not; its compensation deletes it, so the final rows depend on
the race (a customer row created and removed, ids drawn). The same holds for a sales channel
failure. A port should answer only bodies whose three lookups are known to succeed (an existing
region, an existing sales channel or the default, a customer id that exists or an email whose
customer exists), so that no step fails and no compensation runs. Not ported in this batch: the
pricing, the inventory confirmation and the order creation through the module are each a unit of
their own; this note is the starting point.

## The edit routes' successes: waiting on the core

Adding items, item actions, promotions, shipping methods and the confirmation all answer the
preview of a change with `ITEM_ADD`, `SHIPPING_ADD`, promotion or confirmation actions, which the
shared `order_changes::preview` does not build yet (slot 4 of this batch generalizes it in
`order_changes.rs`). Their refusals and 400s are answered; their successes stay Medusa's.
