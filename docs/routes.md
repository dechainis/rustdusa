# Ported routes

Every route here answers a request only when it understands all of it: a live publishable key
linked to a sales channel, no `Origin` (CORS), `If-None-Match` or `x-medusa-locale` header, and
only the query parameters listed. Anything else is forwarded to Medusa, as is every method other
than GET on these paths.

## The generic reader

Regions, currencies, collections, the customer and products are read by one piece of code,
[`graph.rs`](../crates/rustdusa-server/src/graph.rs), from Medusa's own model
([`medusa-model.json`](../crates/rustdusa-server/medusa-model.json), dumped by
`reference/src/scripts/dump-model.ts`). They take **any `fields`** their Medusa route allows:
[`fields.rs`](../crates/rustdusa-server/src/fields.rs) ports Medusa's field selection and is
tested on 510 cases produced by Medusa's own `prepareListQuery`.

What the reader copies from Medusa, each seen on a plain Medusa 2.23.1:

- A level with explicit fields is written with those fields, in that order, then its relations
  in the order they first appear in the field list. Relations that reach into another module
  (a variant's `calculated_price`) come first.
- A level with `*` is written with every column in the entity's definition order, then the
  collections asked for, also in definition order, then what other modules add.
- To-many relations are read with a second query and **no `ORDER BY`** unless Medusa has one (a
  pivot's `id`, a product's image `rank`): rows come as Postgres returns them, and the same
  statement is run here, keys inlined as Medusa's ORM writes them.
- In a `*` level, a to-one relation nobody asked for still shows: `null` without a foreign key,
  the whole row when the same request loaded it elsewhere (the ORM's identity map), `{"id": ...}`
  otherwise. A reference back to the level above is left out.
- Dates are `Date.toISOString()`; numbers are written as JavaScript prints them (`1.0` in a
  `jsonb` is `1`). A number JavaScript would print differently sends the request to Medusa.

It declines, and the request goes to Medusa, for what it was not checked against: a relation of
another module the route did not provide, a to-one relation asked for under a `*` level, a
dangling reference, a column type it does not know.

Checked with `tools/compare_reads.py scenarios/reads-store.txt`: 73 paths with different `fields`
on a seeded plain Medusa, 73 identical byte for byte, 68 answered by rustdusa.


Each route here was checked against responses recorded from Medusa 2.23.1 with
[rust-anything](https://github.com/erkamyaman/rust-anything) (`app record --http`, then
`app replay --build <rustdusa>`), on a sanitized copy of a real store. Behavior was read from
Medusa's source (`@medusajs/medusa/dist/api/store/...`) and from Postgres's statement log while
Medusa answered, not guessed.

## `GET /store/product-categories`, `GET /store/product-categories/:id`

Code: [`crates/rustdusa-server/src/store/categories.rs`](../crates/rustdusa-server/src/store/categories.rs).
Recorded cases: 14, all passing. Planting a wrong order for the children makes 5 of them fail,
which is how we know the check catches it.

**Answered in Rust when** the request has a live publishable key linked to a sales channel, no
`Origin`, `If-None-Match` or `x-medusa-locale` header, and only these query parameters, each once:

| Parameter | Accepted values |
| --- | --- |
| `fields` | absent, or the storefront's `*category_children, *parent_category, *parent_category.parent_category` |
| `limit` | digits, 1 to 1000 (default 50) |
| `offset` | digits (default 0) |
| `handle` | one non-empty value |
| `parent_category_id` | `null` (root categories) or one `pcat_…` id |

Only `fields` is accepted on `/:id`. Everything else is forwarded to Medusa: `q`, `order`,
`include_ancestors_tree`, `include_descendants_tree`, operators (`created_at[$gt]`), arrays,
`locale`, and malformed values, whose validation errors stay Medusa's.

**Medusa behavior kept on purpose:**

- Only `is_active = true` and `is_internal = false` categories are listed, ordered by `id`, then
  `rank`.
- The parent (`parent_category`) is joined with no `is_active`/`is_internal` filter, and nested
  with every column (`mpath`, `is_active`, `is_internal`, `deleted_at`).
- Children (`category_children`) come from a second query with **no `ORDER BY`** and no
  `is_active`/`is_internal` filter, so they arrive in the table's physical order. rustdusa runs the
  same query to get the same order.
- `GET /store/product-categories/<unknown id>` answers **`200 {}`**, not 404: the route checks
  `if (!category)` on the array `query.graph` returns.
- Dates are `Date.toISOString()`: milliseconds, truncated, UTC.
- Headers: `X-Content-Type-Options`, `X-Frame-Options`, `Content-Security-Policy`, `Vary: Origin`,
  `Access-Control-Allow-Credentials` and Express's weak `ETag`.

**Not checked, so forwarded at runtime:** a category whose parent has a parent (three levels), or
whose parent row is missing. The store this was recorded on has two levels; when the data has a
deeper tree, that request goes to Medusa until a recording covers it.

## `GET /store/regions`, `GET /store/regions/:id`

Code: [`store/regions.rs`](../crates/rustdusa-server/src/store/regions.rs). Takes `fields`, and
`limit` (1 to 1000, default 50) and `offset` on the list. Regions not deleted, ordered by `id`.
`payment_providers` (another module), `q` and filters go to Medusa. An unknown or deleted id
answers `404 {"type":"not_found","message":"Region with id: <id> was not found"}`.

## `GET /store/currencies`, `GET /store/currencies/:code`

Code: [`store/currencies.rs`](../crates/rustdusa-server/src/store/currencies.rs). Takes `fields`,
`limit` and `offset`. Ordered by `code`. The code is matched in lower case:
`/store/currencies/PEN` answers the `pen` currency (the recording caught this; the first version
answered 404). `rounding` is a JavaScript number: `0`, `0.05`.

## `GET /store/collections`, `GET /store/collections/:id`

Code: [`store/collections.rs`](../crates/rustdusa-server/src/store/collections.rs). Takes
`fields`, `limit` (default 10), `offset` and one `handle`. Newest first (`order by created_at
desc`). When `fields` asks for `products`, it is answered here only when no product at all points
at the returned collections, so `products` is `[]`; otherwise Medusa serializes the products.

## `GET /store/customers/me`

Code: [`store/customers.rs`](../crates/rustdusa-server/src/store/customers.rs) and
[`auth.rs`](../crates/rustdusa-server/src/auth.rs). Takes `fields`.

Answered here for a bearer JWT signed with `JWT_SECRET` (HS256, what Medusa issues), not expired,
of a registered customer, with no MFA pending and no cookie on the request. Any other credential
(a session cookie, an invalid or expired token, a registration token) is forwarded: Medusa answers
its own 401s and keeps its other auth paths. `orders` (another module) goes to Medusa.

Checked by `scenarios/customer-account.json`: register, create the customer, log in, add
addresses, update, with the profile read in between; 14 steps, same answers, rows and events.

## `GET /store/products`

Code: [`store/products.rs`](../crates/rustdusa-server/src/store/products.rs).

**Answered in Rust when** the request carries no `Authorization` or `Cookie` (a customer can
change prices) and has only:

| Parameter | Accepted values |
| --- | --- |
| `fields` | anything the route allows |
| `region_id` | a region id; needed for prices |
| `limit` | digits, 1 to 1000 (default 50) |
| `offset` | digits (default 0) |
| `handle` | one value |
| `category_id[0]` | one category id (how `qs` writes a one-element array) |
| `order` | `-created_at` or `title` |

Everything else is forwarded: `q`, `id`, `collection_id`, `country_code` (tax lines), `cart_id`,
other orders.

**Then answered only if the data holds no case left to Medusa.** Each of these sends the request
to Medusa, at runtime:

- prices asked for without a `region_id` (Medusa uses the store's default region);
- a variant with no price in the region's currency, or several, or one from a price list, with
  price rules or with a quantity tier;
- `inventory_quantity` with a publishable key of more than one sales channel (Medusa refuses);
- a variant with images assigned to it, or an option value not linked to its product;
- two images of a product with the same rank, or two products of a page with the same sort key
  (their order would be arbitrary);
- `sales_channels` and other relations of another module.

**Medusa behavior kept on purpose:**

- Published products, of the key's sales channels when the store has more than one sales channel;
  with one, Medusa drops that filter. A `category_id` must be active and public, then it is a
  plain link filter.
- Pages come from Medusa's inner query: `group by` product, order by the sort key, then the first
  image's `rank` (deleted images included). No `order` means by `id`.
- With a `region_id`, `variants.calculated_price` is added to the fields when absent.
  `calculated_price` is the one price of the region's currency; `calculated_amount` is
  `parseFloat(amount)` and `raw_calculated_amount` the stored `raw_amount`, even where the two
  disagree; tax-inclusive when the currency's price preference says so; the original price is the
  same price.
- `variants.inventory_quantity` is replaced in the field list by `variants.id` and
  `variants.manage_inventory`, and the quantity is set, last, only on variants that manage
  inventory: for each inventory item the variant needs, the stock available (stocked minus
  reserved) at the locations of the key's sales channel, divided by the quantity needed and
  rounded down; the smallest of them, or `null` with no item.
- `variants.images` is the product's images: images assigned to no variant go to every variant.
- Variants picked field by field still carry their `id`, after the fields asked for.
- The pivot queries of the product (tags, categories, options) join the product and the to-one
  relations it loaded, as Medusa's ORM writes them.

Checked on a real store (67 recorded cases; the product page of each of 702 products, every
category's cards and every catalog page, 814 requests, all identical) and on the plain Medusa,
whose seeded products have variant options and managed inventory.
