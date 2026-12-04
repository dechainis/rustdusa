# Ported routes

Every route here answers a request only when it understands all of it: a live publishable key
linked to a sales channel, no `Origin` (CORS), `If-None-Match` or `x-medusa-locale` header, and
only the query parameters listed. Anything else is forwarded to Medusa, as is every method other
than GET on these paths.

## The generic reader

Regions, currencies, collections, the customer and products are read by one piece of code,
[`graph.rs`](../rust/app/src/graph.rs), from Medusa's own model
([`medusa-model.json`](../rust/app/medusa-model.json), dumped by
`reference/src/scripts/dump-model.ts`). They take **any `fields`** their Medusa route allows:
[`fields.rs`](../rust/app/src/fields.rs) ports Medusa's field selection and is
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

Checked with `tools/compare_reads.py scenarios/reads-store.txt`: 101 paths with different
`fields` on a seeded plain Medusa (the starter's seed plus `reference/src/scripts/seed-extra.ts`:
tags, types, collections, categories three levels deep), 101 identical byte for byte, 91 answered
by rustdusa.


Each route here was checked against responses recorded from Medusa 2.23.1 with
[rust-anything](https://github.com/erkamyaman/rust-anything) (`app record --http`, then
`app replay --build <rustdusa>`), on a sanitized copy of a real store. Behavior was read from
Medusa's source (`@medusajs/medusa/dist/api/store/...`) and from Postgres's statement log while
Medusa answered, not guessed.

## `GET /store/product-categories`, `GET /store/product-categories/:id`

Code: [`store/categories.rs`](../rust/app/src/store/categories.rs). Takes `fields`
over the category, its parent and its children, and on the list `limit` (default 50), `offset`,
one `handle` and `parent_category_id` (`null` for the roots, or one id). `q`, `order`,
`include_ancestors_tree`, `include_descendants_tree`, `products` and deeper relations go to
Medusa.

**Medusa behavior kept on purpose:**

- Only `is_active = true` and `is_internal = false` categories are listed, ordered by `id`, then
  `rank`. The parent and the children are read with no such filter.
- A parent's own parent is never written, even when `fields` asks for
  `parent_category.parent_category`.
- **A read that writes.** When `fields` replaces the defaults (`fields=name,...`) and asks for
  both the parent and the children in full, Medusa sets every category's `updated_at` to now.
  rustdusa forwards exactly that request, so the side effect stays Medusa's. Found by recording
  the database after each request.
- `GET /store/product-categories/<unknown id>` answers **`200 {}`**, not 404: the route checks
  `if (!category)` on the array `query.graph` returns.

Checked on a real store (14 recorded cases; planting a wrong order for the children makes 5
fail) and on the plain Medusa, three levels deep.

## `GET /store/product-tags`, `/store/product-types`, `/store/product-options` (and `/:id`)

Code: [`store/simple.rs`](../rust/app/src/store/simple.rs): one description per
route. Not deleted, ordered by `id`, with `limit` (default 50), `offset` and `fields`. An unknown
id answers Medusa's 404 (`Product tag with id: <id> was not found`). Filters and `q` go to
Medusa, as does `products` under them, which tags and types include by default: Medusa applies
its published-products rules there, so those routes are answered here when `fields` leaves
`products` out.

## `GET /store/regions`, `GET /store/regions/:id`

Code: [`store/regions.rs`](../rust/app/src/store/regions.rs). Takes `fields`, and
`limit` (1 to 1000, default 50) and `offset` on the list. Regions not deleted, ordered by `id`.
`payment_providers` (another module), `q` and filters go to Medusa. An unknown or deleted id
answers `404 {"type":"not_found","message":"Region with id: <id> was not found"}`.

## `GET /store/currencies`, `GET /store/currencies/:code`

Code: [`store/currencies.rs`](../rust/app/src/store/currencies.rs). Takes `fields`,
`limit` and `offset`. Ordered by `code`. The code is matched in lower case:
`/store/currencies/PEN` answers the `pen` currency (the recording caught this; the first version
answered 404). `rounding` is a JavaScript number: `0`, `0.05`.

## `GET /store/collections`, `GET /store/collections/:id`

Code: [`store/collections.rs`](../rust/app/src/store/collections.rs). Takes
`fields`, `limit` (default 10), `offset` and one `handle`. Newest first (`order by created_at
desc`). When `fields` asks for `products`, it is answered here only when no product at all points
at the returned collections, so `products` is `[]`; otherwise Medusa serializes the products.

## `GET /store/carts/:id`

Code: [`store/carts.rs`](../rust/app/src/store/carts.rs), [`totals.rs`](../rust/app/src/totals.rs),
[`decimal.rs`](../rust/app/src/decimal.rs). Takes `fields`. No login is needed: the cart id is the
secret.

The cart, its items, shipping methods, addresses and credit lines come from the cart module; the
customer, the region, each item's product and variant, the promotions and the payment collection
come from other modules, through Medusa's links.

**Medusa behavior kept on purpose:**

- Totals are computed only when `fields` names one of the totals the cart module looks for; with
  none, the answer has no total at all. They are exact decimals written as JavaScript numbers,
  0 when within 0.0001 of zero.
- An item or a shipping method asked for with `*` also shows its `adjustments` and `tax_lines`,
  then each total and each total's raw decimal.
- `customer`, `payment_collection` and other links are left out when there is none; an address
  that is not set is `null`, and its `..._id` key is left out.
- A shipping method always carries its `id`.
- An unknown id answers `404 {"type":"not_found","message":"Cart with id '<id>' not found"}`.

**Sent to Medusa at runtime:** a cart asked for whole (`fields=*`), a `*` level over items or
shipping methods that have tax lines or adjustments (the totals Medusa writes on those were not
compared), several promotions on one cart (their order was not compared).

Checked with 54 recorded cases (four carts: empty, with items, ready to pay, completed with its
payment; 49 `fields` variations) and with the totals of 14 carts computed by Medusa's own
function.

## `POST /store/carts`

Code: [`store/carts.rs`](../rust/app/src/store/carts.rs) (`create`),
[`events.rs`](../rust/app/src/events.rs). The first write served by rustdusa: Medusa's
`createCartWorkflow` for the request a storefront starts with.

**Answered in Rust when** the request is anonymous (no `Authorization`, no `Cookie`), its JSON
body is exactly `{"region_id": "<id>"}`, the publishable key has one sales channel, the region
exists and has more than one country, and `REDIS_URL` is set.

**What it does, as Medusa does:** inserts the cart (the region's currency, the key's sales
channel, `created_at` equal to `updated_at`, to the millisecond), publishes `cart.cart.created`
then `cart.created` on Medusa's bus, and answers the cart exactly as `GET /store/carts/:id`
would, with the request's `fields`.

**Sent to Medusa:** anything else in the body (items, an email, addresses, a currency, promotion
codes, metadata), a logged-in customer, a key with several sales channels, a region with a single
country (Medusa starts that cart with a shipping address), an unknown region.

Checked by the recorded case (answer, the row, the two events) and by
`scenarios/cart-basic.json`, where Medusa then adds items to the cart rustdusa created.

## `POST /store/carts/:id/line-items`

Code: [`store/cart_items.rs`](../rust/app/src/store/cart_items.rs). Medusa's `addToCartWorkflow`
([research](../rust/research/add-to-cart.md)), for the case a storefront starts with.

**Answered in Rust when** the request is anonymous, its JSON body is exactly
`{"variant_id": "<id>", "quantity": <whole number above 0>}`, and:

- the cart is open and has no shipping address, shipping method, payment collection, promotion
  or locale, and no line item of that variant yet;
- the store has no automatic promotion;
- the variant's product is published, and the variant has exactly one plain price in the cart's
  currency (no price list, rule or quantity tier);
- a variant that manages inventory has the stock, at the locations of the cart's sales channel,
  for the quantity asked (and does not allow backorder).

**What it does, as Medusa does:** in one transaction that locks the cart row, inserts the
`cart_line_item` built from the variant and its product (`title` the product's, `subtitle` the
variant's, the thumbnail, type and collection names, `requires_shipping`, the unit price and its
raw decimal, `metadata` `{}`); then publishes `cart.line-item.created` and `cart.updated`, and
answers the cart as a read would. The cart row itself is not touched, as in Medusa.

**Sent to Medusa:** everything else. A variant already in the cart (Medusa adds to its
quantity), a cart with an address (tax lines), shipping methods, a payment collection or
promotions (all refreshed by the workflow), a completed or unknown cart, a draft product, a
missing price, not enough stock, a fractional quantity, `metadata` or a custom price in the body.

**Known gap:** Medusa serializes writes on a cart with its locking module; rustdusa locks the
cart row. A write in Medusa and one in rustdusa on the same cart at the same instant are not
serialized against each other.

Checked by 13 recorded cases (two answered in Rust with the same row and events, the rest
forwarded with Medusa's own answers) and by `scenarios/cart-basic.json`: rustdusa creates the
cart and adds two items, then Medusa changes a quantity and removes an item on those rows.

## `GET /store/customers/me`, `/store/customers/me/addresses`, `/store/customers/me/addresses/:id`

Code: [`store/customers.rs`](../rust/app/src/store/customers.rs) and
[`auth.rs`](../rust/app/src/auth.rs). Each takes `fields`; the address list also
`limit` (default 50) and `offset`, ordered by `id`. Another customer's address, or a missing one,
answers `404 Address with id: <id> was not found`.

Answered here for a bearer JWT signed with `JWT_SECRET` (HS256, what Medusa issues), not expired,
of a registered customer, with no MFA pending and no cookie on the request. Any other credential
(a session cookie, an invalid or expired token, a registration token) is forwarded: Medusa answers
its own 401s and keeps its other auth paths. `orders` (another module) goes to Medusa.

Checked by `scenarios/customer-account.json`: register, create the customer, log in, add
addresses, update, with the profile and the addresses read in between; 20 steps, same answers,
rows and events, 10 of them answered by rustdusa.

## `GET /store/products`

Code: [`store/products.rs`](../rust/app/src/store/products.rs).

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
