# Ported routes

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

Code: [`crates/rustdusa-server/src/store/regions.rs`](../crates/rustdusa-server/src/store/regions.rs).

**Answered in Rust when** the request passes the same header and key checks as above and has
only `limit` (1 to 1000, default 50) and `offset` on the list, and no query string on `/:id`.
`q`, `id`, `currency_code`, `name`, `fields` and operators go to Medusa.

**Medusa behavior kept on purpose:**

- Regions not deleted, ordered by `id`.
- `countries` come from a second query with **no `ORDER BY`**, in the table's physical order;
  each country is every column of `region_country` (`c0.*`), in table order.
- An unknown or deleted id answers `404 {"type":"not_found","message":"Region with id: <id> was not found"}`.

## `GET /store/currencies`, `GET /store/currencies/:code`

Code: [`crates/rustdusa-server/src/store/currencies.rs`](../crates/rustdusa-server/src/store/currencies.rs).

**Answered in Rust when** as for regions: `limit` and `offset` only on the list, nothing on
`/:code`, and an ASCII code.

**Medusa behavior kept on purpose:**

- Ordered by `code`.
- The code is matched in lower case: `/store/currencies/PEN` answers the `pen` currency. The
  recording caught this; the first version answered 404.
- `rounding` is a JavaScript number: `0`, `0.05`.

## `GET /store/collections`, `GET /store/collections/:id`

Code: [`crates/rustdusa-server/src/store/collections.rs`](../crates/rustdusa-server/src/store/collections.rs).
The recorded store has no collections, so three test collections (one deleted) were added to
the disposable copy before recording.

**Answered in Rust when** the list has only `limit` (default 10), `offset`, one `handle` and
`fields=*products`, and `/:id` has no query string.

**Medusa behavior kept on purpose:**

- Newest first (`order by created_at desc`, the validator's `-created_at`).
- With `fields=*products`, `products` is `[]`. It is answered here only when no product at all
  points at the returned collections; otherwise Medusa serializes the products.
- `404 {"type":"not_found","message":"Collection with id: <id> was not found"}`.

## `GET /store/products`

Code: [`crates/rustdusa-server/src/store/products.rs`](../crates/rustdusa-server/src/store/products.rs).
Recorded cases: 28 (21 answered in Rust, 7 forwarded on purpose). Also compared outside the
recordings: the product page of every published product (702), the cards of every category
and every page of the catalog in both sorts, 814 requests, all identical byte for byte. Flipping
`is_calculated_price_tax_inclusive` makes the price cases fail with that field named.

**Answered in Rust when**, besides the header and key checks, the request carries no
`Authorization` or `Cookie` (a customer can change prices) and has only:

| Parameter | Accepted values |
| --- | --- |
| `region_id` | required: a region id |
| `fields` | required: one of the storefront's three strings (cards, list, product page) |
| `limit` | digits, 1 to 1000 (default 50) |
| `offset` | digits (default 0) |
| `handle` | one value |
| `category_id[0]` | one category id (how `qs` writes a one-element array) |
| `order` | `-created_at` or `title` |

Everything else is forwarded: `q`, `id`, `collection_id`, `country_code` (tax lines),
`cart_id`, other `fields`, other orders.

**Then answered only if the data holds no case left to Medusa.** Each of these sends the
request to Medusa, at runtime:

- a variant that manages inventory (`inventory_quantity` is only added to those);
- a variant with no price in the region's currency, or several, or one from a price list, with
  price rules or with a quantity tier;
- a variant with option values, or with images assigned to it;
- an option value not linked to its product (Medusa drops it);
- a product in a collection, or whose type is deleted;
- two images of a product with the same rank, or two products of a page with the same sort key
  (their order would be arbitrary);
- a category whose parent has a parent, or whose parent row is missing;
- one sales channel or fewer in the store (Medusa then drops the sales channel filter).

**Medusa behavior kept on purpose:**

- Published products linked to the key's sales channels; a `category_id` must be active and
  public, then it is a plain link filter.
- Pages come from Medusa's inner query: `group by` product, order by the sort key, then the
  first image's `rank` (deleted images included). No `order` means by `id`.
- Variants, option values, tags and categories are loaded with **no `ORDER BY`**: rustdusa runs
  the same statements, with ids inlined as Medusa's ORM writes them, to get the same order.
  Options follow the link table's `id`, images their `rank`.
- `variants.images` is the product's images: images assigned to no variant go to every variant
  (`assignImagesToVariants`).
- `calculated_price`: the one price of the region's currency; `calculated_amount` is
  `parseFloat(amount)` and `raw_calculated_amount` the stored `raw_amount`, even where the two
  disagree; tax-inclusive when the currency's price preference says so; the original price is
  the same price.
- A category's `parent_category` is the full parent (without its own `parent_category`) when
  the same page loaded that parent as a product category, and `{"id": ...}` when it did not:
  the ORM's identity map.
- The key order differs per `fields` string (`tags` before or after `variants`, variant
  `images` or not); each of the three is written as Medusa writes it.
- Numbers as JavaScript prints them: `real` dimensions and `jsonb` metadata go through
  `parseFloat`/`JSON.parse` in Node, so `1.0` is `1`. A number JavaScript would print
  differently (exponents, integers past 2^53) sends the request to Medusa.
