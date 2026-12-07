# Customers, inventory and logistics depth (batch 8)

What the admin routes of customers, customer groups, stock locations, inventory items and levels,
reservations, shipping options and profiles, fulfillment sets, regions, tax rates and regions,
return and refund reasons still forwarded, and what Medusa 2.23.1 does in those cases. Code:
`rust/app/src/inventory_depth.rs` and the route modules it is used from.

## Lists

- `normalizeQuery` (`framework/dist/http/utils/validate-query.js`) runs before zod: an array of
  one string is that string split on commas (`email[]=a,b` is `["a","b"]`). `query_filters::parse`
  does it now (it did not before: such a request would have been answered with one value).
- `qs.parse(..., { arrayLimit: Infinity })` makes `key[0]=a&key[1]=b` an array in index order.
- `createOperatorMap()` takes `$re`; MikroORM writes it as Postgres `~` (`getRegExpOperator`,
  `~*` only with `$flags`). Taken on text columns.
- `booleanString()` is `union([boolean, string]).refine(["true","false"].includes(v.toLowerCase()))`:
  `TRUE` is valid (filtered as `true`), anything else is the refinement's `Invalid input`.
- `with_deleted`: `createFindParams` preprocesses only `"true"`/`"false"`; any other string is
  `Expected type: 'boolean' for field 'with_deleted', got: '<value>'`.
- A `union([string, array(string)])` filter given operators fails both options on type:
  `Expected type: 'string, array' for field '<key>', got: '[object Object]'` (`formatUnionError`
  then `formatInvalidType`, the received value printed by a template literal).
- `fields=*` on a retrieve (customer, address, refund reason...) gives the planner a root
  expand named `""` that adds nothing: dropped, as the lists already did.
- `order` on a root whose query joins (stock locations, tax regions) is the plain column order
  when the column has no repeated value among the filtered rows (the same rule as the customer
  lists).
- Filters ported for customer groups (`id`, `name`, `created_by`, dates, `q` on `name`), addresses
  (`company`, `city`, `country_code`, `province`, `postal_code`, `q` on the searchable columns),
  return reasons (`q` on `value`, `label`), refund reasons (`id`, dates, `q` on `label`, `code`,
  `description`), regions, tax regions (`country_code`, `province_code`, `parent_id` with
  operators; `q` on the codes) and shipping profiles (`type`, `name`; `q` has no searchable column
  and stays Medusa's).
- A session cookie whose `connect.sid` is not signed with `COOKIE_SECRET`: express-session starts a
  new session, `saveUninitialized: false` neither stores it nor sends a cookie, `authenticate`
  goes on to the bearer token. The admin_customers lists answer it as if no cookie came.

## Errors from the database

The modules map Postgres errors with `dbErrorMapper` (`utils/dist/dal/mikro-orm/db-error-mapper.js`):

- `23505` (unique): `400 invalid_data`, `<Table name with spaces, first letter upper> with
  <key>: <value>, ..., already exists.`, keys and values from the error's detail
  (`/\([^\(]*\)/g`, split on `,`), `t`/`f` written `true`/`false`.
- `23503` (foreign key): `404 not_found`, `You tried to set relationship <key>: <value>, but such
  entity does not exist`.

So a taken email, group name, sku, level, default tax rate, tax region, profile name, fulfillment
set or zone name, and an insert referencing a row that does not exist at all (customer, group,
item, tax region or rate, fulfillment set, shipping option, parent return reason), are answered by
running the same insert or update in a transaction and mapping Postgres' own error, then rolling
back. A soft-deleted referenced row satisfies the key (Medusa then writes): left to Medusa.

## Module and route errors (nothing written)

- Inventory: `validateInventoryLocationsStep`: `404 Stock locations with ids: <ids> was not found`
  (on an item's creation the item is inserted first, so a taken sku comes before it, and the
  compensation removes the item). `ensureInventoryLevels`: `404 Item <item> is not stocked at
  location <location>` (level update, reservation, whatever the item or quantity). The level
  DELETE route: `404 Inventory Level for Item <item> at Location <location> not found`, `400
  not_allowed Cannot remove Inventory Level <item> at Location <location> because there are
  reservations at location`; then the workflow: `Cannot remove Inventory Levels for <location>
  because there are stocked items at the locations. Use force flag to delete anyway.` An update of
  an item that is not live: `404 InventoryItem with id "<id>" not found`.
- Regions: the region is inserted, then `validateCountries` (`Countries with codes: "<codes>" do
  not exist`, `... are already assigned to a region`), then `validatePaymentProvidersExists`
  (`404 Payment providers with ids <ids> not found or not enabled`).
- Return reasons: an update that matches nothing makes the route read `result[0].id`: `500
  {"code":"unknown_error",...}`. Refund reasons: `404 RefundReason with id "<id>" not found`.
- Service zones: the update route calls `retrieveFulfillmentSet` first: `404 FulfillmentSet with
  id: <id> was not found`.
- Shipping option rules: `validateRule` refuses `in`/`nin` with a string value before inserting;
  an update of a rule with no row is the module's `404 ShippingOptionRule with id "<id>" not
  found`; deleting ids no rule has deletes and publishes nothing, the answer names them.

## Answers with nothing written

- Deleting a customer that is not there: only the workflow's `customer.deleted`.
- `metadata: {}` on a customer whose metadata is a non-empty object: nothing changes, only
  `customer.updated`.
- An address update or delete of an address that is not the customer's (or does not exist): the
  update's selector matches nothing and the customer is answered; the delete of an id no address
  has deletes nothing.
- Deleting a customer group, return reason or refund reason that is not live; updating a stock
  location that is not live (`200 {}`); removing stock location links that do not exist.

## Left to Medusa

The 500 of a date Postgres refuses (whether MikroORM converts the value first is not checked), an
`order` on `metadata` or a relation, `$and`/`$or`, the `groups` filter, several taken countries
(their order is the unordered read's), the products listed by a shipping profile deletion (the
link table's physical order), decimal quantities on levels, and the batch level routes.
