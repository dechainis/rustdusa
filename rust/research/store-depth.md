# Store depth: the refusals of the Store API reads and writes

Read from Medusa 2.23.1 (`@medusajs/framework/dist/http/router.js`, the store routes'
`middlewares.js`, `validators.js` and `route.js`, `api/utils/middlewares/products/*`,
`core-flows/customer`). Ported in `rust/app/src/store/store_depth.rs`; the routes keep their own
success cases.

## Middleware order on `/store`

`router.js` applies, for every `/store` path, in this order: CORS, `ensurePublishableApiKey`,
the locale middleware, `authenticate("customer", ["bearer", "session"], { allowUnauthenticated })`,
then the route's own middlewares (`authenticate` without `allowUnauthenticated` on
`GET /store/orders` and `/store/customers/me*`, `validateAndTransformBody`, then
`validateAndTransformQuery`, then the route's other middlewares), then the handler.

- `ensurePublishableApiKeyMiddleware`: `!isPresent(header)` (absent or empty) is
  `400 not_allowed "Publishable API key required in the request header: x-publishable-api-key.
  You can manage your keys in settings in the dashboard."`. An unknown or revoked key is another
  400 (left to Medusa: this port only goes on with a live key linked to a sales channel).
- The strict `authenticate` 401s are `auth_answers::gate`'s; here a route goes on only for a
  customer's plain valid token (`auth::bearer`) or, with `allowUnauthenticated`, for what
  `cart_actor::actor` reads (none, or a customer's token).

## Query schemas

`validateAndTransformQuery` runs `zodValidator` on the query object (`qs.parse`), made strict at
the top. Issues come in the schema's shape order, then one `unrecognized_keys` issue with every
unknown key in query order; the message is `Invalid request: ` and at most three issues joined by
`; `.

- `createSelectParams()`: `{ fields?: string }`.
- `createFindParams()`: `fields`, then `offset` and `limit` (`z.preprocess`: a non-empty string
  goes through `parseInt`, then `z.number()`: `limit=abc` is `NaN`, an `invalid_type` that
  `formatError` writes with the original value: `Expected type: 'number' for field 'limit', got:
  'abc'`; `limit=1x` is `1` and passes), `order` (string), `with_deleted` (`"true"`/`"false"`
  become booleans).
- `booleanString()`: `z.union([z.boolean(), z.string()]).refine(v => ["true","false"]
  .includes(v.toString().toLowerCase()))`: any case of `true`/`false` passes; anything else is the
  refinement's default message `Invalid input`.
- `z.string()` required and missing: `Field '<key>' is required`.
- Route schemas: orders `StoreGetOrderParams` (select) and `StoreGetOrdersParams` (find, `id`,
  `status`, `$and`, `$or`); shipping options `StoreGetShippingOptions` (find, `cart_id` required,
  `is_return` booleanString, `$and`, `$or`); payment providers (find, `region_id` required);
  return reasons (find); variants list (find, the context keys `region_id`, `country_code`,
  `province`, `cart_id`, `sales_channel_id`, then the filters, `allow_backorder` and
  `manage_inventory` booleanString); variant retrieve (select and the context keys); product
  retrieve `StoreGetProductsParams` (find, context keys and many product filters: only the first
  part is listed in Rust, so any other key goes to Medusa); `POST /store/returns`
  `ReturnsParams` (find, `id`, `order_id`, `$and`, `$or`).

Bodies (`StorePostReturnsReqSchema`, `StoreCreateCustomer`, `StoreUpdateCustomer`) are generated
into `validation/schemas.rs` by `tools/zod_schemas.js` and run by `validation::check`.

## Route checks after validation

- `GET /store/orders/:id`: `getOrderDetailWorkflow` filters `is_draft_order: false`; its
  `useQueryGraphStep` has `throwIfKeyNotFound`: `404 Order id not found: <id>`. The route reads
  no actor, so a customer's token answers as an anonymous request.
- `GET /store/orders` with a `status` that is not a value of `order_status_enum`: the database
  refuses the cast and Medusa answers `500 { code: "unknown_error", type: "unknown_error",
  message: "An unknown error occurred." }` (recorded).
- `GET /store/payment-providers?region_id=`: zod passes the empty string; the handler throws
  `400 not_allowed "You must provide the region_id to list payment providers"`. `order` is the
  link module's list order: `order=id` orders the `region_payment_provider` rows by their `id`.
- Product routes, `normalizeDataForContext` then `setPricingContext` (price path
  `calculated_price` on the variant routes, `variants.calculated_price` on the products): prices
  are asked when a field is the path or under it, or when `region_id` is given. The region is
  `region_id`, else the cart's (`cart_id`, left to Medusa), else `stores[0].default_region_id`;
  none is `400 Missing required pricing context to calculate prices - region_id`; a region the
  module does not find is `400 Region with id <id> not found when populating the pricing
  context`. These run before the handler, so before its 404.
- `GET /store/product-variants/:id`: `404 Product variant with id: <id> was not found` for a
  variant not deleted, of a published product linked to a key's sales channel; the same on
  `GET /store/products/:id` (`Product with id: <id> was not found`).
- `GET /store/product-tags/:id`, `/store/product-types/:id`: the 404 does not depend on the
  fields (the default `*products` included).
- A customer's token on the product and variant routes changes only the pricing context
  (`setPricingContext` adds the customer's groups): without prices the answer is the anonymous
  one.
- `POST /store/customers`: the route throws `400 Request already authenticated as a customer.`
  when `auth_context.actor_id` is set (after the body and query validation).
  `validateCustomerAccountCreation`: `retrieveAuthIdentity` of a missing identity is
  `404 AuthIdentity with id: <id> was not found`; an email whose customer has an account, with an
  identity, is `422 { code: "invalid_request_error", type: "duplicate_error", message: "Customer
  with this email already has an account" }`. Both before anything is written.

## Left to Medusa (not ported here)

- Writes on a completed cart (`POST /store/carts/:id`, line items): `validateCartStep` runs beside
  `updateCartsStep`, which writes and is compensated; and a completed cart whose customer is gone
  answers the customer's 404 (parallel steps).
- `GET /store/product-tags` and `/store/product-types` with their default `*products`: the
  product module's `populateWhere` (`status: published`) on a relation read without ORDER BY,
  several products per row in the fixture.
- Orders with `*items` or `payment_collections.*` fields beyond what `orders.rs` was checked for.
