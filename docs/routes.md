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

## `POST /store/carts/:id`

Code: [`store/cart_update.rs`](../rust/app/src/store/cart_update.rs). Medusa's `updateCartWorkflow`
([research](../rust/research/cart-update.md)), for an email or metadata on a plain cart.

**Answered in Rust when** the request is anonymous, its JSON body is `{"email"}`, `{"metadata"}`
or both, and:

- the email is plain (letters and digits joined by `._+-`, plain domain labels, a final label of
  letters) and no customer has it yet, in any case;
- the metadata is a non-empty object of strings, booleans, nulls, safe integers and arrays or
  objects of those (so is the cart's), and without an email the merge changes something;
- the cart is open, has no customer, address or locale, its region and sales channel are live
  (the channel enabled), its currency is its region's, and without a new email it has no email;
- the cart has no shipping method, payment collection, promotion, item adjustment or item tax
  line, and the store has no automatic promotion.

**What it does, as Medusa does:** in one transaction that locks the cart row, creates the guest
customer for a new email (in lower case) and updates the cart: `email` and `customer_id`, the
metadata merged as `mergeMetadata` does (a key set to `""` is removed), `updated_at`; then
publishes `customer.customer.created` (with an email), `cart.cart.updated` and `cart.updated`,
and answers the cart as a read would.

**Sent to Medusa:** everything else: `region_id`, addresses, `sales_channel_id`, `promo_codes`,
`locale`, `additional_data`, `null` values, `{}` metadata, a merge that changes nothing (Medusa
then skips the UPDATE and `cart.cart.updated` but still publishes `cart.updated`), fractions,
an email a customer already has, a cart with a customer, a completed or unknown cart.

**Quirks kept (in Medusa):** a completed cart answers 400 only after it was updated and
compensated (its `updated_at` changes, no event); a cart with an email and no customer gets an
unlinked guest customer on any update; a new `sales_channel_id` is not checked against the
publishable key; any update sets the cart's currency to its region's.

**Known gap:** the lock, as for the other cart writes.

Checked by 16 recorded cases (`zz-cart-update`; four answered in Rust with the same rows and
events, plus `writes-012-cart-set-email`) and by `scenarios/cart-update.json`.

## `POST` and `DELETE /store/carts/:id/line-items/:line_id`

Code: [`store/cart_items.rs`](../rust/app/src/store/cart_items.rs). Medusa's
`updateLineItemInCartWorkflow` and `deleteLineItemsWorkflow`
([research](../rust/research/add-to-cart.md)).

**Answered in Rust when** the request is anonymous, the cart passes the same checks as an added
item (open; no shipping address, shipping method, payment collection, promotion or locale; no
automatic promotion in the store), and the line item is a live item of that cart with no tax
lines or adjustments; for the update, the JSON body is exactly `{"quantity": <whole number 1 to
1,000,000, other than the item's>}`, the item has no custom or compare-at price, its product is
published, re-pricing gives back exactly the item's unit price, raw price and tax inclusiveness,
and a managed variant has the stock for the new quantity; for the delete, there is no body.

**What it does, as Medusa does:** in one transaction that locks the cart row, the update writes
the item's `quantity` and `updated_at`; the delete soft-deletes it (`deleted_at`, `updated_at`).
Then it publishes `cart.line-item.updated` or `cart.line-item.deleted`, and `cart.updated`. The
update answers the cart as a read would; the delete answers
`{"id", "object": "line-item", "deleted": true, "parent": <cart>}`. The cart row is not touched.

**Sent to Medusa:** quantity 0 (Medusa runs the delete workflow inside the update), `metadata`
in the body, a price that changed since the item was added (Medusa re-prices on every update),
custom or compare-at prices, items with tax lines or adjustments, a cart with an address, a
completed cart, the same quantity, unknown items (Medusa's 404) and validation errors.

**Quirks kept (in Medusa):** a fractional quantity is stored rounded (the column is an integer);
Medusa deletes items of a completed cart (rustdusa sends that to Medusa); quantity 0 publishes
`cart.updated` twice.

**Known gap:** the lock, as for adding an item.

Checked by 21 recorded cases (`zz-cart-items`) and by `scenarios/cart-items.json`.

## `GET /store/shipping-options`, `GET /store/payment-providers`

Code: [`store/shipping_options.rs`](../rust/app/src/store/shipping_options.rs),
[`store/payment_providers.rs`](../rust/app/src/store/payment_providers.rs); notes in
[`research/shipping-options.md`](../rust/research/shipping-options.md).

Shipping options take `cart_id` and `is_return` (`true`/`false`): the options of the fulfillment
sets of the cart's sales channel, by `id`, whose service zone matches the shipping address (country,
province, city) and whose rules hold for `{is_return, enabled_in_store: "true"}`, each with its
flat price from the pricing module (`region_id` rules, most rules then lowest amount, the region's
or currency's tax preference), `amount`, `is_tax_inclusive` and `insufficient_inventory`, written
by the generic reader from the workflow's own field list (no `fields`: `metadata` is not in the
answer). `limit` and `offset` are accepted by Medusa and ignored; here they, `fields`, a cart with a
locale, `calculated` options, other rules, price lists, tiers, ties, a postal code where a zone has
a `zip` geo zone and soft-deleted rows on the way go to Medusa. An unknown cart answers
`404 {"type":"not_found","message":"Cart id not found: <id>"}`.

Payment providers take `region_id`, `limit` (default 20), `offset` and `fields` within `id` and
`is_enabled`: the region's live `region_payment_provider` links in physical order (no ORDER BY),
counted; an unknown region is an empty page, a disabled provider is listed. A missing or empty
`region_id` (two different 400s), `order` and a link to a deleted provider go to Medusa.

`POST /store/shipping-options/:id/calculate` asks the fulfillment provider for a price: not ported.

Checked by 22 recorded cases (`zz-shipping-options`, plus `writes-006` and `writes-007`, now
answered in Rust) and by `scenarios/cart-basic.json`, whose shipping options step is answered in
Rust.

## `GET /store/products/:id`, `/store/product-variants` (and `/:id`), `/store/return-reasons` (and `/:id`), `GET /store/orders`

Code: [`store/products.rs`](../rust/app/src/store/products.rs) (`retrieve`),
[`store/variants.rs`](../rust/app/src/store/variants.rs),
[`store/return_reasons.rs`](../rust/app/src/store/return_reasons.rs),
[`store/orders.rs`](../rust/app/src/store/orders.rs) ([research](../rust/research/store-reads.md)).

- **One product** takes `fields` and `region_id`, anonymous only, with the list's pricing and
  inventory rules. The product must be published and linked to one of the key's sales channels
  even in a store with one channel; otherwise Medusa's 404. **Medusa behavior kept on purpose:**
  the route always pushes `categories.is_internal`, so every answer has `categories` (with
  `fields=id,title`, `[{"is_internal": false}, ...]`, internal ones included); internal
  categories are dropped only when the fields named categories.
- **Product variants** take `fields`, `region_id`, and on the list `limit` (default 20) and
  `offset`: variants of published products in the key's channels, by `id`. Answered only when the
  fields leave out `images`: Medusa builds them from the product's images in the request's ORM
  context, so the request with no `fields`, whose defaults have `*images`, goes to Medusa.
- **Return reasons**: not deleted, by `id`, `limit` 20, parent and children.
  `GET /store/return-reasons/<unknown id>` answers **`200 {}`**, not 404.
- **Orders**: only the list of a logged-in customer (bearer token) who has no order: an empty
  page. A customer with any order, filters, `order` and `GET /store/orders/:id` go to Medusa.

Checked by 76 recorded cases (`zz-store-reads`) and by `tools/compare_reads.py
scenarios/reads-store-2.txt` on a copy of the fixture with return reasons added: 69 paths
identical byte for byte, 54 answered by rustdusa.

## `POST /auth/customer/emailpass`, `/auth/customer/emailpass/register`, `POST /auth/token/refresh`

Code: [`auth_routes.rs`](../rust/app/src/auth_routes.rs) ([research](../rust/research/auth.md)).
Medusa's emailpass provider and token routes. Login checks the password against the stored
scrypt-kdf hash (the 96-byte format, parameters read from the hash) and answers `{ token }` or
`401 Invalid email or password`; registration creates the `auth_identity` and its
`provider_identity` with a hash Medusa accepts (logN 15, r 8, p 1, no event), returns the same
identity again when it has no actor and the password matches, or `401 Identity with email
already exists`; refresh signs a new token for a valid bearer token with an actor. Tokens are
HS256 with `JWT_SECRET`, Medusa's claims in Medusa's order, `exp` one day after `iat`.

**Answered in Rust when** the body is JSON with exactly `email` and `password` (non-empty
strings) and the request has no cookie, `Authorization` (login, register) or query string; for
refresh, a valid bearer token with an actor id, `auth_provider` emailpass, `mfa_enabled: false`,
and an empty or JSON-object body.

**Sent to Medusa:** an identity with an enabled MFA factor, soft-deleted identities, a stored hash
that is not canonical base64 of 96 bytes, metadata whose key order JavaScript would change, a
refresh without an actor, of another provider, or after a password change
(`password_updated_at`), every other provider and actor, and sessions (`/auth/session`:
express-session's Redis store). Assumes Medusa's default auth settings (no
`requireActorAssociation`, `authVerificationsPerActor`, `authMethodsPerActor.customer`,
`jwtOptions`, `hashConfig`, no `JWT_PUBLIC_KEY`); see the open question in
[MAP.md](../rust/MAP.md).

Checked by 16 recorded cases (`zz-auth`) and `scenarios/auth.json` (27 steps, 15 answered by
rustdusa): Medusa logs in with the hashes rustdusa writes and accepts the tokens it signs, and
rustdusa logs in with the hashes Medusa writes and refreshes the tokens it signs.

## Adding a variant already in the cart, and `POST /store/carts` with `items`

Code: [`store/cart_items.rs`](../rust/app/src/store/cart_items.rs),
[`store/carts.rs`](../rust/app/src/store/carts.rs) ([research](../rust/research/add-to-cart.md)).

`POST /store/carts/:id/line-items` with a body of exactly `{ variant_id, quantity }` on a plain cart
merges into the one live item of that variant that `findMatchingLineItem` picks (no metadata, where
`null` and `{}` both count as absent, and no custom price), when the variant's one plain price for
the summed quantity equals the item's price, the item has no compare-at price, tax lines or
adjustments, the summed quantity is at most a million, and a managed variant has the stock for the
whole summed quantity. It writes the item's `quantity` and `updated_at`, and publishes
`cart.line-item.updated` and `cart.updated`. With no matching item it creates one, as for a new
variant.

`POST /store/carts` with `items` (1 to 20 `{ variant_id, quantity }`, each of a different variant,
no automatic promotion in the store) inserts the cart and one line item per entry in body order,
without merging, each priced and stock-checked for its own quantity, and publishes
`cart.cart.created`, one `cart.line-item.created` per item, and `cart.created`.

**Sent to Medusa:** two or more matching items (Medusa takes the first in unordered row order), a
price that changed since the item was added, metadata in the body or on a created item, an empty
`items` list, one variant twice in `items`. **Quirk kept (in Medusa):** in a new cart, two items of
one variant are stock-checked separately, so together they may exceed the stock. The Store API has
no batch line-item route in 2.23.

Checked by 20 recorded cases (`zz-cart-zmerge`) and `scenarios/cart-merge.json`.

## `POST /store/carts/:id/taxes`, and addresses on `POST /store/carts/:id`

Code: [`store/cart_taxes.rs`](../rust/app/src/store/cart_taxes.rs),
[`store/cart_update.rs`](../rust/app/src/store/cart_update.rs). Medusa's `updateTaxLinesWorkflow`
and `updateCartWorkflow` ([taxes](../rust/research/taxes.md),
[cart update](../rust/research/cart-update.md)), for the case where the tax module gives no line.

**Answered in Rust when** the request is anonymous and the cart is open, has no locale, shipping
method (for the update), payment collection, promotion or tax line, and the shipping country has no
live tax rate in any of its tax regions (its region without a province, if any, using `tp_system`):
- taxes: no body or `{}`, a shipping address with a country;
- update: a body of `email`, `metadata`, `shipping_address`, `billing_address` (addresses without
  `id`, string or null fields, a plain metadata, a shipping country of the region as given); the
  cart's customer is kept (none, registered, or a guest with the cart's email); a shipping address
  that forces the refresh needs every item to price back exactly as it is.

**What it does, as Medusa does:** taxes writes nothing and answers the cart. The update inserts one
`cart_address` row per address (the old row stays, unlinked), updates the cart, and publishes
`customer.customer.created` (new email), `cart.address.created` (billing, then shipping),
`cart.cart.updated`, `cart.updated`.

**Sent to Medusa:** any applicable tax rate (the fixture has none yet, so the rated case cannot be
checked), existing tax lines, addresses with `id`, `null` addresses, upper-case or foreign shipping
countries (Medusa's 400), carts without a country (taxes: 400), completed or unknown carts, a body
with `fields` on taxes, items the re-pricing would change.

**Quirks kept (in Medusa):** the shipping country is compared case-sensitively (`DE` is a 400) while
the billing address is stored unchecked; unknown keys inside an address are stripped, not refused (an
empty address row is created); a `null` directly inside an array in any metadata is a 500 (refused
by the port); tax lines are always recreated with new ids, never updated.

Checked by 28 recorded cases (`zz-store-addresses-taxes`) and `scenarios/cart-address.json`.

## `POST /store/carts/:id/shipping-methods`

Code: [`store/cart_shipping.rs`](../rust/app/src/store/cart_shipping.rs)
([research](../rust/research/shipping-methods.md)). Medusa's `addShippingMethodToCartWorkflow`.

**Answered in Rust when** the request is anonymous with a JSON body of exactly `{ option_id }` on an
open cart with no locale, payment collection, promotion or item adjustment, in a store without
automatic promotions, the option is listed for the cart by the `GET /store/shipping-options` code
with a flat price and the manual provider, and the cart's earlier method (at most one) is replaced
(same or no profile, no adjustments). Taxes are answered when none apply, when the country has no
tax region, or with one system-provider region with no rate or a single default rate without rules
(one `cart_shipping_method_tax_line`, provider `system`).

**What it does, as Medusa does:** writes the method (`data` `{}`), soft-deletes the replaced one (its
tax lines stay live, as in Medusa), publishes `cart.shipping-method.created`, `.deleted`,
`cart.shipping-method-tax-line.created` and `cart.updated`, and answers the cart as a read.

**Sent to Medusa:** arrays, `data`, `additional_data`, errors, calculated options, other providers,
other tax setups, promotions, payment collections, methods of other profiles kept beside the new one.

Checked by 14 recorded cases (`zz-store-shipping-methods`) and `scenarios/cart-shipping.json`.

## `POST /store/payment-collections`, `POST /store/payment-collections/:id/payment-sessions`

Code: [`store/payment_collections.rs`](../rust/app/src/store/payment_collections.rs)
([research](../rust/research/payments.md)). Medusa's `createPaymentCollectionForCartWorkflow` and
`createPaymentSessionsWorkflow` with its system provider, `pp_system_default`.

**Answered in Rust when** the request is anonymous, its JSON body is exactly `{"cart_id"}` or
`{"provider_id": "pp_system_default"}` (with an optional plain `data` object), and the query has only
`fields`; for the collection, the cart already has one linked collection (answered as it is, no
write, as Medusa does whatever the cart's state), or it is open with no tax lines, adjustments or
credit lines and a total a JavaScript number holds exactly; for the session, the collection is
`not_paid`, linked to one open cart whose region has the provider (linked and enabled), and has at
most one previous session, of the system provider, not authorized and without a payment.

**What it does, as Medusa does:** the collection is a `payment_collection` row (the cart's currency,
its total as `amount` and `raw_amount`, `not_paid`) and the `cart_payment_collection` link, with
`payment.payment-collection.created` and `LinkCartPaymentCollection.attached`; the session
hard-deletes the previous one and inserts the new (`pending`, the collection's amount, `data` as sent
or `{}`, `context` and `metadata` `{}`), with `payment.payment-session.deleted` and
`payment.payment-session.created`. Both answer `{ payment_collection }` with the request's `fields`.

**Sent to Medusa:** a logged-in customer, any other provider, several previous sessions, a collection
with no cart, carts with tax lines, adjustments or credit lines, and every error. **Quirks kept (in
Medusa):** fields outside the route's allowed list are dropped silently; an unknown collection
answers 500 `unknown_error`; the region check ignores `is_enabled`. The cart routes ported earlier
decline a cart with a payment collection (Medusa then refreshes it: see the research note).

Checked by 18 recorded cases (`zzz-zpayment-collections`) and `scenarios/cart-payment.json`.

## `POST /store/customers`, `POST /store/customers/me`, and the customer's addresses

Code: [`store/customer_writes.rs`](../rust/app/src/store/customer_writes.rs)
([research](../rust/research/customer-writes.md)). `POST /store/customers`
(`createCustomerAccountWorkflow` with an actorless registration token), `POST /store/customers/me`
(`updateCustomersWorkflow`), and `POST /store/customers/me/addresses`,
`POST|DELETE /store/customers/me/addresses/:id` (the address workflows), answered with Medusa's rows
and events and the customer read again with the request's `fields`.

**Quirks kept:** a guest customer with the same email does not stop an account (a second customer
row is created); setting `is_default_shipping`/`is_default_billing` first clears it on every address
of the customer, the updated one included, so re-setting a default writes the address twice (two
`customer.customer-address.updated`); deleting an address is a hard `DELETE`, and its answer's `id`
is the customer's id.

**Sent to Medusa:** workflow errors (except the address 404), `null` on creation, `{}`/`null`
metadata on updates, no-op updates (`customer.updated` is published even then), `orders` in
`fields`, cookies, MFA, soft-deleted addresses.

Checked by 23 recorded cases (`zzz-customer-writes`; creating a customer needs a token made during
the run, so it is covered by the scenario) and `scenarios/customer-writes.json`.

## Cart tax lines with rates

Code: [`taxes.rs`](../rust/app/src/taxes.rs), used by `POST /store/carts/:id`,
`POST /store/carts/:id/taxes` and `POST /store/carts/:id/shipping-methods`
([research](../rust/research/taxes.md)).

Ports `getTaxLines` of the tax module with the system provider: the live tax regions of the
address's country (no province) and of its province (lower case), none without the country region;
each item's candidates (defaults, and rates with a rule on its product or product type; shipping
option for a method), scored as `prioritizeRates`; the best, plus the parent region's best when it
is combinable in a province region. One line per rate (`provider_id` `system`, the rate's name, code
and rate). The taxes route and a forced refresh replace the cart's lines (new rows; other live lines
of live items and methods soft-deleted; a replaced method's lines stay live, a Medusa quirk kept); a
new shipping method gets its lines inserted. The cart module's `*-tax-line.created|deleted` events
are published. A tax-line level asked with `*` next to a total shows each line's `total`,
`subtotal` and raw twins.

**Sent to Medusa:** another tax provider, two candidates tied for the best score (Postgres order
decides), soft-deleted rules, non-ASCII codes, gift card items, payment collections, locales, and
carts without a country on the taxes route.

The fixture's rates are in Italy (`reference/src/scripts/seed-taxes.ts`): a default 22, a rule for
Clothing at 10, and a combinable province (`it-mi`) at 2.5. Checked by 13 recorded cases
(`zzzz-store-taxes-rates`) and `scenarios/cart-taxes.json`.

## Payment collection refresh

Code: [`store/payment_refresh.rs`](../rust/app/src/store/payment_refresh.rs)
([research](../rust/research/payment-refresh.md)). `refreshPaymentCollectionForCartWorkflow`.

The line item routes (add, update, delete), `POST /store/carts/:id` and
`POST /store/carts/:id/shipping-methods` no longer decline a cart only because it has a payment
collection. In the route's transaction, after its writes, the cart's total is compared with the
collection's `raw_amount`. When it changed, the collection's session (at most one,
`pp_system_default`, deletable, no payment) is hard-deleted and the collection's
`amount`/`raw_amount`/`updated_at` updated, with `payment.payment-session.deleted` and
`payment.payment-collection.updated` in the route's event group. When it is the same, nothing is
written.

**Sent to Medusa:** several sessions, other providers, collections not `not_paid`, several links, a
currency change, totals with tax lines, adjustments or credit lines, amounts a JavaScript number
does not hold exactly. Checked by 10 recorded cases (`zzzz-payment-refresh`) and
`scenarios/cart-payment-refresh.json` (33 steps, all in Rust).

## `POST /store/carts/:id/complete`, `GET /store/orders/:id`

Code: [`store/cart_complete.rs`](../rust/app/src/store/cart_complete.rs),
[`store/orders.rs`](../rust/app/src/store/orders.rs) ([research](../rust/research/complete-cart.md)).
Medusa's `completeCartWorkflow` with the system provider, and `getOrderDetailWorkflow`.

**Answered in Rust when** the request is anonymous, has no body and only `fields`. The cart is
open, with items and shipping methods without tax lines or adjustments, plain prices and whole
quantities, shipping profiles covered, no credit line or promotion, and a total above zero. It has
one `not_paid` collection with one `pending` `pp_system_default` session for its whole amount,
enabled in the region. Each managed variant has one inventory item with stock at the sales
channel's one location.

**What it does, as Medusa does:** in one transaction, the order's addresses (copied with the cart
address's dates), order, summary, shipping methods and `order_shipping`, line items and
`order_item`, the `order_cart` and `order_payment_collection` links, the cart's `completed_at`,
reservations and the levels' `reserved_quantity`, the session `authorized`, the `payment`, and the
collection `authorized`. Events: `order.placed` at priority 10, `reservation-item.created`, and every
module event. The order is answered in Rust when the fields are its own columns, `summary` or the
statuses; otherwise the request is forwarded after the write, and Medusa, finding the order linked
to the cart, only reads it. A cart that already has its order is validated again and its order
answered. `GET /store/orders/:id` is answered for the same fields, adding `id`, `status`,
`version`, `payment_collections`, `fulfillments: []` and the two statuses, when the order has no
fulfillment and at most one collection with nothing captured.

**Sent to Medusa:** every error, a logged-in customer, taxes, adjustments, promotions, credit
lines, a total of zero or less, other providers or several sessions, several stock locations,
backorders, and answers with totals, items, addresses or shipping methods. **Quirks kept:** the
system provider overwrites the session's `data` with `{}`; `version` and `metadata` are not allowed
fields and are dropped; the order address keeps the cart address's `created_at`. Checked by 21
recorded cases (`zzzzz-complete`; none completes a cart, since a session's id is born during the
recording) and `scenarios/checkout.json` (33 steps end to end; both orders written by rustdusa).

## `POST` / `DELETE /store/carts/:id/promotions`

Code: [`store/cart_promotions.rs`](../rust/app/src/store/cart_promotions.rs)
([research](../rust/research/promotions.md)). `updateCartPromotionsWorkflow`.

Answered for an anonymous JSON body of exactly `{ promo_codes }` on an open cart without shipping
methods, payment collection or item tax lines, whose adjustments all have a code, in a store
without automatic promotions, when the codes to apply end up none, or one standard active
promotion without campaign, rules, limit or tax-inclusive flag, targeting items or the order,
percentage or fixed, `across` or `each`, in the cart's currency or none. Every coded adjustment is
soft-deleted and the promotion computed alone (`calculateAdjustmentAmountFromPromotion`, exact
`MathBN`); the amount is stored as the JavaScript number it becomes between workflow steps. Every
live `cart_promotion` link is soft-deleted, then one is upserted (a dismissed link is revived with a
new id and its old dates). Module events: `cart.line-item-adjustment.created/deleted`,
`LinkCartPromotion.detached/attached`; no `cart.updated`. Several promotions at once, campaigns,
rules, buy-get, shipping promotions, carts with methods, collections or taxes, and errors go to
Medusa. The fixture's promotions: `reference/src/scripts/seed-promotions.ts` (codes only, none
automatic). Checked by 27 recorded cases (`zzzz-store-promotions`) and
`scenarios/cart-promotions.json`.

## `POST /store/carts/:id/customer`, and a customer's token on the cart routes

Code: [`store/cart_actor.rs`](../rust/app/src/store/cart_actor.rs)
([research](../rust/research/customer-carts.md)). `transferCartCustomerWorkflow` and the `/store`
auth middleware.

Only `POST /store/carts` and `POST /store/carts/:id/customer` read the actor: the other cart routes
answer a valid customer bearer token as they answer no token; a cookie or a token this port cannot
verify goes to Medusa. `POST /store/carts` with a token creates the cart with the customer's
`customer_id` and `email`. The transfer is answered when the cart already belongs to that customer
(Medusa writes nothing, even on a completed cart), or when the forced refresh would write nothing
more: then one UPDATE of the cart and `cart.cart.updated` and `cart.customer_transferred` with
`{ "id" }` only (Medusa sends an undefined `customer_id`: quirk kept). Medusa does not check whose
cart it is (quirk kept). Checked by 17 recorded cases (`zz-customer-carts`) and
`scenarios/customer-cart.json`.

## `POST /auth/customer/emailpass/reset-password`, `/update`, `POST/DELETE /auth/session`

Code: [`auth_reset.rs`](../rust/app/src/auth_reset.rs), [`auth_session.rs`](../rust/app/src/auth_session.rs)
([research](../rust/research/auth.md)).

Reset always answers `201 Created` (text), whether the email exists or not; for a known one it
deletes the identity's earlier reset tokens, stores the new one (`sha256` of a random v4 UUID, 15
minutes) and publishes `auth.password_reset` with the HS256 reset token. Update consumes that token
(single use) and writes the new scrypt hash with `password_updated_at`, answering
`{ success: true }`, or `401 Invalid token`. Sessions are express-session's in Medusa's Redis:
`POST` stores the bearer token's claims under `sess:<id>` and sets the signed `connect.sid` cookie
(`Secure; SameSite=Lax` and only over HTTPS in production, as `medusa start` runs), `DELETE` destroys
it; Medusa accepts sessions rustdusa makes and the reverse. Every other ported route forwards a
request carrying `connect.sid`: Medusa moves the session's expiry and stores it again on every
request. `RUSTDUSA_AUTH=off` forwards every `/auth` route ([ADR-016](../rust/DECISIONS.md)).
Checked by 28 recorded cases (`zz-auth2`) and `scenarios/auth-sessions.json`.

## Admin API: login and reads

Code: [`admin/`](../rust/app/src/admin/), [`admin_catalog/`](../rust/app/src/admin_catalog/),
[`admin_customers/`](../rust/app/src/admin_customers/) ([research](../rust/research/admin.md),
[catalog](../rust/research/admin-catalog.md), [customers](../rust/research/admin-customers.md)).

`POST /auth/user/emailpass` is the customer's login with the `user` actor. The reads answer a plain
valid bearer token of a `user` (Medusa does not look the user up on reads), when the RBAC module is
not installed, with `limit`, `offset`, any `fields` and, where noted, `order` on one stored column:

- `GET /admin/users/me`, `/admin/users`, `/admin/stores`, `/admin/regions`, `/admin/currencies`,
  `/admin/sales-channels`, `/admin/stock-locations`, `/admin/api-keys`, `/admin/tax-regions`,
  `/admin/shipping-profiles` (each with `/:id`);
- `GET /admin/products` (+ variants), `/admin/product-variants`, `/admin/product-categories`,
  `/admin/collections`, `/admin/product-tags`, `/admin/product-types`, `/admin/inventory-items`,
  `/admin/price-lists` (each with `/:id`);
- `GET /admin/customers` (+ addresses), `/admin/customer-groups`, `/admin/promotions`,
  `/admin/campaigns`, `/admin/return-reasons`, `/admin/refund-reasons`, `/admin/notifications`,
  `/admin/fulfillment-providers`, `/admin/payments/payment-providers`, `/admin/shipping-options`.

**Medusa behavior kept on purpose:** `GET /admin/api-keys?fields=id,token` answers a secret key's
stored hash (`omitToken` blanks it only when `type` was read); several retrieves answer `200 {}`
for an unknown id (stores, tax regions, shipping profiles, tags, types, collections, refund reasons,
a customer's address); `/admin/promotions/:id` matches the id or the code; refund reasons default to
a limit of 15. **Sent to Medusa:** secret API keys, sessions, filters, `q`, `with_deleted`,
`fields=*` at the root, other `order`s, every write, and tax regions while a province region exists
(the parent's tax rates, written through the ORM's identity map, are not reproduced yet). Checked
by 332 recorded cases (`zz-admin-basics`, `zz-admin-catalog`, `zz-admin-customers`) and
`tools/compare_reads.py` on `scenarios/reads-admin*.txt` with `--bearer`.

## Workers (event bus)

Code: [`worker/`](../rust/app/src/worker/) ([research](../rust/research/workers.md)). No HTTP
routes. With `RUSTDUSA_WORKER=on` (off by default) rustdusa consumes Medusa's `events-queue` in
place of the BullMQ worker of a Medusa in `shared`/`worker` mode; run Medusa with
`MEDUSA_WORKER_MODE=server`. It runs BullMQ 6.7.6's own scripts with Medusa's defaults (concurrency
1, 30 s locks renewed every 15 s, stalled check every 30 s). Events no plain-Medusa subscriber
listens to are completed; `order.created` and `payment.webhook_received` are failed with a reason,
kept for a Medusa worker to retry. The workflow engine's queues and scheduled jobs stay in Medusa
([ADR-017 to ADR-019](../rust/DECISIONS.md)). Checked by `tools/worker-check.sh`: per scenario, same
answers, rows and event log as Medusa's worker, every job completed exactly once.

## Orders with totals: `GET /store/orders/:id`, `GET /store/orders`, the completion answer, `GET /admin/orders` (and `/:id`, `/:id/preview`, `/:id/changes`)

Code: [`order_totals.rs`](../rust/app/src/order_totals.rs), [`store/orders.rs`](../rust/app/src/store/orders.rs),
[`admin/orders.rs`](../rust/app/src/admin/orders.rs) ([research](../rust/research/orders.md)). Ports the order
module's `formatOrder` with `decorateCartTotals` (Medusa 2.23 has no `decorateOrderTotals`): each order item
merged into its line item as `detail`, totals from the current quantity, `refundable_total`, the lifecycle
totals, the raw twins, the summary's `pending_difference`; tested as text against Medusa's own function
(`order-totals-golden.json`, 14 orders). Answered: the order's columns, `summary`, totals and statuses, plus,
with totals, exactly the route's default relations; the admin list (limit 15), detail (drafts too), preview of
an order with no change, and changes when there are none. The completion answer is now written in Rust.
**Quirks kept:** totals outside `shouldIncludeTotals` are left out when asked alone; an item of quantity 0 has
`refundable_total: null` with raw `"NaN"`; the preview ignores `fields`. **Sent to Medusa:** filters, `q`,
`order`, the admin `version`, other relations, tax lines, adjustments, credit lines, transactions,
fulfillments, several payment collections, captured or refunded amounts, order changes, unknown orders.
Checked by 35 recorded cases (`a-orders`) and `scenarios/orders.json`.

## The generic reader: the identity map, and admin taxes

Code: [`graph.rs`](../rust/app/src/graph.rs), [`admin/taxes.rs`](../rust/app/src/admin/taxes.rs),
[`admin/tax_writes.rs`](../rust/app/src/admin/tax_writes.rs) ([research](../rust/research/admin-taxes.md)).
A row reached through a relation is written with every collection the request loaded on it elsewhere
(MikroORM's identity map: a province's parent region with its `tax_rates`), relations to the type of any
ancestor are skipped, and inverse one-to-ones of rows joined in through a to-one relation are left out. Admin
tax regions with provinces and promotions asked with `*campaign` are now answered. Admin taxes:
`GET /admin/tax-rates` (+ `/:id`), `/admin/tax-providers`, `/admin/price-preferences` (+ `/:id`, limit 300);
writes of tax rates and their rules, tax regions (create, delete), price preferences. **Quirks kept:** a soft
delete reloads every cascaded row, deleted ones included, and publishes `<object>.updated` for rows already
deleted. **Sent to Medusa:** every module or database error, `rules` on a rate update, a region with
provinces on delete, a cascade with rules on more than one rate (its events come in the order of concurrent
queries). Checked by 55 recorded cases (`zzzzzz-admin-taxes`) and `scenarios/admin-taxes.json`.

## Admin catalog writes

Code: [`admin_catalog/catalog_writes.rs`](../rust/app/src/admin_catalog/catalog_writes.rs),
[`admin_catalog/product_writes.rs`](../rust/app/src/admin_catalog/product_writes.rs)
([research](../rust/research/admin-product-writes.md)). Tags, types and collections: create, update, soft
delete, with the module and workflow events. `POST /admin/products` for a product with its own options,
variants naming a value of each option, prices without rules or quantities, sales channels and a shipping
profile: product, options, values, pivots, link rows, a default inventory item per managed variant, a price set
per variant, and the product, pricing, inventory and link events. `POST /admin/products/:id` (title, subtitle,
description, status) and a variant's title. **Quirk kept:** channel and profile ids are not checked. **Sent to
Medusa:** product and variant deletes, adding variants, option and category routes, images, tags, type,
collection, metadata, dimensions, inventory items, price rules, non-ASCII titles that make a handle. Checked
by 35 recorded cases (`zzzzzz-admin-products`) and `scenarios/admin-products.json`.

## Admin inventory

Code: [`admin_inventory/`](../rust/app/src/admin_inventory/) ([research](../rust/research/admin-inventory.md)).
`POST /admin/inventory-items` (at most one level), `POST` and `DELETE /admin/inventory-items/:id`, the item's
location levels (create, update, delete), `POST /admin/stock-locations`, `GET /admin/reservations` (+ `/:id`)
and a fulfillment set's service zone. Whole quantities only. **Quirks kept:** deleting an unknown item answers
200 with its event; a level with only incoming stock can be deleted, one with stock never can. **Sent to
Medusa:** batch routes, reservation writes, stock location updates, deletes and links, fulfillment set writes,
merged metadata, cascading deletes, decimals. Checked by 61 recorded cases (`zzzzzz-admin-inventory`) and
`scenarios/admin-inventory.json` (the store and Medusa's cart see the stock rustdusa writes).

## Admin writes: customers, groups, users, invites

Code: [`admin_customers/writes.rs`](../rust/app/src/admin_customers/writes.rs),
[`admin/users_writes.rs`](../rust/app/src/admin/users_writes.rs)
([research](../rust/research/admin-customer-writes.md)). Customers (create a guest, update, delete a guest),
their addresses, one-id group memberships from either side, customer groups (create, update, delete), users
(update, delete another user and its identity), and the six invite routes (an HS256 token as Medusa's, a day
long; accept creates the user). **Quirks kept:** soft deletes do not detach group memberships; an accepted
invite stays `accepted: false`; the resend's `token_generated` event carries the action `created`. **Sent to
Medusa:** workflow errors, `null` on creation, `{}`/`null` metadata on updates, roles, multi-id batches,
customers with accounts, the admin address delete of another customer's address. Checked by 54 recorded
cases (`zzzzzz-admin-customers-w`) and `scenarios/admin-customers.json`.

## Admin writes: promotions, campaigns, price lists

Code: [`admin_pricing/`](../rust/app/src/admin_pricing/) ([research](../rust/research/admin-pricing.md)).
Campaigns (usage or spend budgets), standard promotions without rules or campaign, price lists without
prices, and `GET /admin/promotions/rule-attribute-options/:rule_type`. **Quirks kept:** deleting an unknown id
answers 200 with the workflow event; a deleted promotion or campaign leaves its application method or budget
live; the price list update publishes no module event. **Sent to Medusa:** rule batches, campaign promotions,
price list prices and products, rule value options, buy-get, prices. Checked by 49 recorded cases
(`zzzzzz-admin-pricing`) and `scenarios/admin-pricing.json` (a promotion created in Rust applied to a cart).

## Admin writes: settings

Code: [`admin/settings_writes.rs`](../rust/app/src/admin/settings_writes.rs),
[`admin/api_key_writes.rs`](../rust/app/src/admin/api_key_writes.rs),
[`admin/region_writes.rs`](../rust/app/src/admin/region_writes.rs) ([research](../rust/research/admin-settings.md)).
Regions (countries in Medusa's two statements, price preference, providers), sales channels (and their
products), the store's name and metadata, shipping profiles, shipping option types, API keys (a random token
shown once, a secret one stored as Node's `scrypt`; update, revoke, delete, sales channels). **Quirks kept:** the
store's metadata is replaced and its row written even when nothing changes; deleting an API key deletes the
row; a region's price preference outlives it. **Sent to Medusa:** unknown keys, workflow errors that need more
lookups, no-op updates, links that exist already, the store's currencies and locales, every shipping option
write. Checked by 40 recorded cases (`zzzzzz-admin-settings`) and `scenarios/admin-settings.json`.

## Admin reads: locales, translations, payments, workflow executions, layouts

Code: [`admin/`](../rust/app/src/admin/) ([research](../rust/research/admin-misc.md)). `GET /admin/locales`
(+ `/:code`), `/admin/translations`, `/admin/payments` (+ `/:id`), `/admin/workflows-executions` (+ `/:id`,
`/:workflow_id/:transaction_id`, which Medusa filters only by `workflow_id`), `/admin/layouts/configurations`.
Workflow execution dates are `timestamp without time zone`, read by Node in its own time zone: answers with
them are forwarded. Feature flags, plugins, modules, property labels, views, index, uploads, draft orders and
translation settings depend on configuration rustdusa cannot read and go to Medusa. Checked by 65 recorded
cases (`zz-admin-misc`) and `tools/compare_reads.py scenarios/reads-admin-misc.txt --bearer`.

## `POST /store/returns`, `GET /store/locales`, `POST /store/search`, shipping calculation, session client data, auth for admin users

Code: [`store/returns.rs`](../rust/app/src/store/returns.rs), [`store/locales.rs`](../rust/app/src/store/locales.rs),
[`store/search.rs`](../rust/app/src/store/search.rs), [`store/shipping_calculate.rs`](../rust/app/src/store/shipping_calculate.rs),
[`store/payment_session_update.rs`](../rust/app/src/store/payment_session_update.rs) ([research](../rust/research/returns.md)).
Returns: only the refusals before any write (an accepted return needs order totals and goes to Medusa).
Locales with one store and at most one locale. Search: a plain Medusa exposes no index, so every valid body is
`404 No search index named "<entity>"` (`RUSTDUSA_STORE_SEARCH=off` for stores with indexes). Calculation with
the manual provider: Medusa's `500 unknown_error`. Session client data with the system provider. Admin users:
register, reset-password and update as the customer's. Checked by 33 recorded cases (`account-store-rest`) and
`scenarios/returns.json`, `scenarios/store-rest.json`.

## Cart lock shared with Medusa

Code: [`locking.rs`](../rust/app/src/locking.rs) ([research](../rust/research/locking.md)). With
`RUSTDUSA_LOCKING=redis` (Medusa on `@medusajs/locking-redis`), every cart write Medusa locks takes Medusa's
`medusa_lock:<cart id>` with the provider's own Lua scripts and timeouts, and releases it before a declined
request is forwarded. Unset or `memory`: the row lock only; any other value: those writes are forwarded.
**Required in production:** with Medusa's default in-memory locking, a write rustdusa serves and one Medusa
serves on the same cart at once are not serialized (`tools/locking-check.sh`: 48 of 61 updates kept without
the shared lock, 61 of 61 with it). The worker completes `payment.webhook_received` for the system provider and
`order.created` without an email as Medusa does ([ADR-020 to ADR-022](../rust/DECISIONS.md)).

## Order edits: `POST /admin/order-edits` (and `/:id`, `/:id/request`, `/:id/confirm`, `/:id/items`, `/:id/items/:action_id`, `/:id/items/item/:item_id`), `POST /admin/order-changes/:id`

Code: [`order_changes.rs`](../rust/app/src/order_changes.rs) (the shared order change core),
[`admin/order_edits.rs`](../rust/app/src/admin/order_edits.rs) ([research](../rust/research/order-edits.md),
[core](../rust/research/order-changes.md)). Ports the order module's changes and actions (create, add, update,
soft delete, the three serializations) and `previewOrderChange` for `edit` changes of `ITEM_UPDATE` actions: the
order formatted again with the actions applied, each touched item carrying its actions with their computed
`amount`, `getSummaryFromOrder`, and the active change embedding the unformatted order entity. Answered: beginning
an edit, an item's whole quantity (with `internal_note`) and requesting the edit with the preview, cancelling an
edit with no action, an `internal_note` update of a change, `GET /admin/orders/:id/preview` with an active change,
and the refusals (missing order 404, no active change 400, a second active change 400) of confirm, add items and
item actions. **Quirks kept:** `created_by` is never set; `quantity_diff` is taken against the order's version
while the preview's amounts follow the actions in order. **Sent to Medusa:** query strings, canceled orders,
several active changes, prices, metadata, `carry_over_promotions`, confirmation, added items, shipping methods,
cancellation of a change with actions, and every preview with other actions, promotions, tax lines or
fulfillments. Checked by 24 recorded cases (`zzzzzzz-order-edits`) and `scenarios/order-edits.json`.

## Admin returns: `GET /admin/returns` (and `/:id`), the guards of every return write, `DELETE /admin/returns/:id/request`

Code: [`admin/returns.rs`](../rust/app/src/admin/returns.rs) ([research](../rust/research/admin-returns.md)).
The list (`limit` 15, `offset`, `fields` among the return's own columns and `*items`) and the retrieve (also
`*items.reason`, each return item carrying the `detail` that `formatReturn` copies from the order item of the
current version, `reason`/`item` after `deleted_at` as Medusa writes them). Every write route answers the
`404 Return id not found` of its workflow's first step for bodies its validator takes (`POST /admin/returns`:
`404 Order id not found`, `400 Order with id <id> has been canceled.`), and the order change guard where it is
read (canceled order, canceled return, `An active Order Change is required to proceed`).
`DELETE /admin/returns/:id/request` is ported in full when the change adds no shipping method and the return has
no items, shipping rows or transactions. Most return routes are therefore answered in Rust **only for their
refusals**: beginning, updating, confirming and receiving a return (answers with `order_preview` or the order with
totals) go to Medusa, as do `*`, filters, `order.*`, returns with a refund, a claim or an exchange, and the
refusals Medusa makes after writing (an order with a change in progress spends a return `display_id`). Checked by
39 recorded cases (`zzzzzzz-admin-returns`) and `scenarios/admin-returns.json`.

## Admin draft orders: `GET /admin/draft-orders` (and `/:id`), `DELETE /admin/draft-orders/:id`

Code: [`admin/draft_orders.rs`](../rust/app/src/admin/draft_orders.rs) ([research](../rust/research/draft-orders.md)).
The list (`getOrdersListWorkflow` filtered `is_draft_order: true`, by id, `limit` 50 by default, `fields`,
`limit`, `offset`; the default `*items` gives the formatted items with their totals) and the retrieve (drafts
only, `fields` only) on the shared order reader; an order with no address leaves the relation out. Delete of a
draft holding only items (one line item), addresses and its summary: the addresses, the order (cascading items and
summary) and the line item hard deleted, with `order.order-address.deleted`, `order.order.deleted`,
`order.order-line-item.deleted`. **Quirks kept:** `?version=` is a 400 although the route reads it; deleting an
order that is not a draft is a 500. **Sent to Medusa:** creating, updating, converting, the `/edit` routes,
filters, `q`, `order`, non-draft or unknown ids, drafts with several line items (their delete events follow the
table's order), shipping methods, changes, links, tax lines or adjustments. Checked by 24 recorded cases
(`zzzzzzz-draft-orders`) and `scenarios/draft-orders.json`.

## Order lifecycle and fulfillments: `GET /admin/orders/:id/line-items`, `POST /admin/orders/:id` (and `/archive`, `/complete`, `/fulfillments`, `/fulfillments/:fulfillment_id/shipments`)

Code: [`admin/order_lifecycle.rs`](../rust/app/src/admin/order_lifecycle.rs),
[`admin/fulfillments.rs`](../rust/app/src/admin/fulfillments.rs) ([research](../rust/research/order-lifecycle.md)).
Line items of an order with at most one line item. The writes answer with a plain `remoteQuery` of the order, read
before writing so an order the reader declines goes to Medusa whole. Update: `email` and `metadata` (merged), one
confirmed `update_order` change per property, `order.updated`. Archive of completed, canceled or draft orders;
complete of pending ones. Fulfillments with the manual provider: the fulfillment, its address and items, the
`order_fulfillment` link, stock and reservations reduced, and a `FULFILL_ITEM` order change applied as a new order
version; shipments set `shipped_at`, add labels and apply a `SHIP_ITEM` version. **Quirks kept:** archive refuses
exactly the orders its message says it accepts; the fulfillment address keeps the order address's dates; shipped
quantities are the fulfillment's (a string in the action), not the body's. **Sent to Medusa:** address and
`locale` updates, refusals, unknown orders, other providers, unmanaged variants, kits, orders with transactions,
credit lines or adjustments, cancel (order and fulfillment), mark-as-delivered (order lock),
`/admin/fulfillments`, `GET /admin/orders/:id/shipping-options`. Checked by 24 recorded cases
(`zzzzzzz-order-lifecycle`) and `scenarios/order-lifecycle.json`.

## Admin payment writes and order transfers

Code: [`admin/payment_writes.rs`](../rust/app/src/admin/payment_writes.rs),
[`order_transfers.rs`](../rust/app/src/order_transfers.rs) ([research](../rust/research/payment-writes.md)).
`POST /admin/payments/:id/capture` (the capture, `captured_at` once fully captured, the collection's amounts, the
`order_transaction` and the order summary, `payment.captured`); an order's payment collections created, deleted,
given a session or marked as paid; transfer requests (admin and store), their cancel and decline. Only with the
system provider. **Quirks kept:** a capture without `amount` asks for the payment's whole amount (a 400 after a
partial capture); the decline workflow never refuses a canceled order. **Sent to Medusa:** refunds, credit lines,
`transfer/accept` and `transfer/guest` (they confirm an order change), `payment-sessions/authorize` (the system
provider never leaves `pending`), other providers, collections of a cart or with several sessions, and every
error. Checked by 39 recorded cases (`zzzzzzz-payments-transfers`) and `scenarios/payments-transfers.json`.

## Admin product options and variants

Code: [`admin_catalog/product_options.rs`](../rust/app/src/admin_catalog/product_options.rs),
[`admin_catalog/variant_writes.rs`](../rust/app/src/admin_catalog/variant_writes.rs)
([research](../rust/research/admin-product-options.md)). Reads of `/admin/product-options` (+ values) and
`GET /admin/products/:id/options` with `fields`, `limit`, `offset` and relations one level deep. Writes: an
option's create, update (`title`, `is_exclusive`) and delete when no product ever had it; an option value's update
and delete; adding a variant to a product, deleting a variant (one price set, at most one inventory item of its
own without stock or reservations); linking an inventory item to a variant. **Quirks kept:** deleting an option
overwrites the `deleted_at` of its already deleted values; options created alone are global; an added variant
gets `variant_rank` 0. **Sent to Medusa:** filters, `q`, `order`, option updates with values or ranks, options a
product has or had, product deletes, the batch routes, images, import and export. Checked by 48 recorded cases
(`zzzzzzz-admin-product-options`) and `scenarios/admin-product-options.json`.

## Admin small writes: return and refund reasons, categories, collection products, campaign promotions

Code: [`admin/reason_writes.rs`](../rust/app/src/admin/reason_writes.rs),
[`admin_catalog/category_writes.rs`](../rust/app/src/admin_catalog/category_writes.rs),
[`admin/campaign_promotions.rs`](../rust/app/src/admin/campaign_promotions.rs)
([research](../rust/research/admin-small-writes.md)). Return and refund reasons: create, update, delete with their
module events. Categories: create without a rerank, update without a rank or parent change (`metadata`
replaced), delete of a leaf (later siblings move up). One product added to or removed from a collection, one
promotion to or from a campaign. **Sent to Medusa:** reranks and tree moves, category product batches, several
ids, missing or deleted ids, updates that change nothing, a return reason with live children,
`POST /admin/customers/export`. Checked by 44 recorded cases (`zzzzzzz-admin-small-writes`) and
`scenarios/admin-small-writes.json`.

## Stock locations, fulfillment sets, shipping options, reservations (admin writes)

Code: `rust/app/src/admin_inventory/{location_writes,reservation_writes}.rs`,
`admin/{fulfillment_set_writes,shipping_option_writes}.rs`, `admin/tax_writes.rs`
([research](../rust/research/stock-fulfillment.md)). Stock location update, delete and their links; fulfillment
set delete and service zones (with geo zones); shipping option create, update, delete and rules batch;
reservations; an item's location levels; the manual provider's options; a tax region's update. **Quirks kept:**
soft deletes cascade over every child row, deleted ones included (stamped again, published as `.updated`); zone
names are unique across all sets; the rules batch without `delete` answers
`deleted.ids: {"__type": "Symbol(WorkflowWorkflowData)"}`. Reservation writes are answered only with the in-memory
locking (with Redis they go to Medusa, which holds the item lock). **Sent to Medusa:** region or ruled prices,
calculated options, option price and rule updates, deleting a location with fulfillment sets, links that exist or
name unknown rows, the level batch routes and the export. Checked by 63 recorded cases
(`zzzzzzz-stock-fulfillment`) and `scenarios/stock-fulfillment.json`.

## The rest of `/auth`, verifications, `GET /auth/mfa/factors`, admin user providers, reset and `POST /admin/users/me`

Code: [`auth_routes.rs`](../rust/app/src/auth_routes.rs), [`auth_reset.rs`](../rust/app/src/auth_reset.rs),
[`auth_verification.rs`](../rust/app/src/auth_verification.rs),
[`admin/user_writes.rs`](../rust/app/src/admin/user_writes.rs) ([research](../rust/research/auth-verification.md)).
The router now has Medusa's own shapes (`/auth/{actor_type}/{auth_provider}[/register|/reset-password|/update|/callback]`,
`/auth/{actor_type}/providers`, `/auth/{auth_provider}/user`); each handler answers `emailpass` with the
`customer` and `user` actors and forwards every other actor type or provider. New answers: the provider list
(Medusa's default module: `emailpass` alone), the emailpass OAuth start and callback 401s, the provider's
`Password/Email should be a string` 401s, `POST /auth/:auth_provider/user` up to the point a user would be
created, the first verification request with the `token` provider, confirming a code, `{ mfa_factors: [] }`, a
user's auth providers, an admin-issued reset token, and the admin's own update. **Assumes** the default auth
module (no extra providers): a store with other providers runs with `RUSTDUSA_AUTH=off`. **Sent to Medusa:**
other providers and actor types, repeated verification requests, expired codes, MFA writes, a user creation
with an email, the RBAC role routes. Checked by 66 recorded cases (`zzzzzzz-auth-users`) and
`scenarios/auth-users.json`.

## Promotion rules, price list prices, the layout configuration

Code: [`admin_pricing/promotion_rules.rs`](../rust/app/src/admin_pricing/promotion_rules.rs),
[`admin_pricing/price_list_prices.rs`](../rust/app/src/admin_pricing/price_list_prices.rs),
[`admin/misc_reads.rs`](../rust/app/src/admin/misc_reads.rs) ([research](../rust/research/promotion-rules.md)).
`GET /admin/promotions/:id/:rule_type` (target and buy rules in the order of Medusa's joined statement),
`GET /admin/promotions/rule-value-options/:rule_type/:rule_attribute_id`, the create half of the rules and target
rules batches, `GET /admin/price-lists/:id/prices`, `GET /admin/layouts/:zone/configuration`. The promotion
retrieve and update (batch 4) now go to Medusa when a target or buy rule holds several values, whose order is
the joined statement's. **Sent to Medusa:** buy rules, rule updates and deletes, every batch error (a failed
batch makes Medusa re-add all of the promotion's rules of that type), product values, price list price batches,
the layout writes, and the routes that depend on Medusa's configuration (feature flags, plugins, modules, index,
search, audit logs, translations, property labels, views, uploads, workflow engine routes). Checked by 62
recorded cases (`zzzzzzz-promo-misc`) and `scenarios/promo-misc.json`.

## Admin claims: `GET /admin/claims` (and `/:id`), the guards of every claim write, `DELETE /admin/claims/:id/request`

Code: [`admin/claims.rs`](../rust/app/src/admin/claims.rs), on the order change guard of
[`order_changes.rs`](../rust/app/src/order_changes.rs) ([research](../rust/research/admin-claims.md)). The list and
retrieve with the default fields (the retrieve with `*additional_items`/`*claim_items` and each item's `detail`, at most
one item per list); the 404s every route makes (`OrderClaim id not found`, the retrieve's `Claim with id: <id> was not
found`, the order's on `POST /admin/claims`, a 500 on `DELETE /:id/inbound/items/:action_id` for a missing claim); the
workflows' validation before any write (order canceled, claim canceled, return canceled on inbound items of a claim with
a return, no active or a closed change); the action lookups (400 on `outbound/items/:a` POST, 500 elsewhere); the 500 of
a shipping method without an active change; a canceled claim's cancel; and `DELETE /:id/request` in full for a claim
without return, items, shipping or transactions. **Quirk kept:** Medusa begins claims on canceled orders (its validation
reads `canceled_at` from a query that does not select it). **Sent to Medusa:** every `order_preview` answer, beginning,
confirming and canceling a claim. Checked by 43 recorded cases (`zzzzzzzz-claims`) and `scenarios/admin-claims.json`.

## Admin exchanges: `GET /admin/exchanges` (and `/:id`), the guards of every exchange write, `DELETE /admin/exchanges/:id/request`

Code: [`admin/exchanges.rs`](../rust/app/src/admin/exchanges.rs) ([research](../rust/research/admin-exchanges.md)). The
list (`limit` 15, `offset`, `fields` among the default columns, `metadata`, `no_notification`, `allow_backorder` and
`*additional_items`) and the retrieve (each additional item carrying the `detail` of the order item of the current
version; `404 Exchange with id: <id> was not found`). Every write answers the `404 OrderExchange id not found` of its
first read (`POST /admin/exchanges`: `404 Order id not found`, `400 Order with id <id> has been canceled.`), the order
change guard where its workflow reads it before writing, and the `:action_id` lookups. `DELETE /:id/request` is ported in
full for an exchange just begun. **Quirks kept:** `fields=*` answers the defaults; the inbound item removal of a missing
exchange is a 500; a missing action is a 500 on three routes. **Sent to Medusa:** every `order_preview` answer,
beginning, confirming, canceling, both shipping method creations, inbound items of an exchange with no return, filters,
exchanges with several additional items (read with no ORDER BY), begin on an order with a change in progress. Checked by
41 recorded cases (`zzzzzzzz-exchanges`) and `scenarios/admin-exchanges.json`.

## Admin returns, the order change routes: request, receive and dismiss items, the return's update, the receive's cancel

Code: [`admin/return_writes.rs`](../rust/app/src/admin/return_writes.rs) ([research](../rust/research/admin-return-writes.md)).
`POST /admin/returns/:id/request-items`, `receive-items` and `dismiss-items` write their `RETURN_ITEM` /
`RECEIVE_RETURN_ITEM` / `RECEIVE_DAMAGED_RETURN_ITEM` actions and answer `{ order_preview, return }`, the preview built
here for a return change. `POST`/`DELETE` on their `:action_id` routes update an action's note and quantity or remove it.
`POST /admin/returns/:id` updates `no_notification`, and `metadata` on a return without metadata. `DELETE
/admin/returns/:id/receive` cancels a receive. Answered when the order's only active change is the return's, with no
`SHIPPING_ADD`, on an order with no tax lines, adjustments, promotions, transactions or credit lines. **Sent to Medusa:**
actions that would not validate (Medusa writes, then compensates), begin, begin receive, confirm request, confirm
receive, cancel and the shipping method routes. Checked by `zzzzzzzz-returns-workflows` and
`scenarios/admin-return-writes.json`.

## Workflow executions: `steps/success`, `steps/failure`

Code: [`admin/workflow_execution_writes.rs`](../rust/app/src/admin/workflow_execution_writes.rs). The validator's
missing-field and bad-`action` 400s, and for a valid body Medusa 2.23.1's constant `500 unknown_error` (an unregistered
workflow, or the request scope's missing `createScope`), written nowhere. `run` and `subscribe` go to Medusa.

## Draft order writes: update, convert, and the edit routes

Code: [`admin/draft_order_writes.rs`](../rust/app/src/admin/draft_order_writes.rs) ([research](../rust/research/draft-order-writes.md)).
Every `/admin/draft-orders/:id` write answers its refusals once the body validates: `404 Order id not found`, `400 Order
<id> is not a draft order` (begin, update, convert), `400 Order is not a draft` and `400 An active Order Change is
required to proceed` (the other edit routes). Full answers: `POST /:id/edit` (a new `edit` change and the preview),
`POST /:id/edit/items/item/:item_id` (an `ITEM_UPDATE` with a whole quantity and an optional note), `POST
/:id/edit/request` (no payment collection, a pending difference not above zero), `DELETE /:id/edit` (a change with no
action or promotion). **Sent to Medusa:** `POST /admin/draft-orders`, the success of update, convert, confirm, items,
item actions, promotions and shipping methods. Checked by `zzzzzzzz-draft-orders` and `scenarios/draft-order-writes.json`.

## Admin products: deletes, batches, variant inventory links and images

Code: [`admin_catalog/product_batches.rs`](../rust/app/src/admin_catalog/product_batches.rs) ([research](../rust/research/admin-product-batches.md)).
`DELETE /admin/products/:id` (a product with at most one live variant, one sales channel and one shipping profile);
`POST /admin/products/batch` and `/:id/variants/batch` with nothing or one entry; `/:id/options/batch` (one global
option added, new or by id, and one unused global option removed); a variant's inventory item link updated and
dismissed, and their batch; the variant image batches. **Quirks kept:** a link update is an upsert with a new id; the link
batch creates links for unknown variants; deleting an unknown product still publishes `product.deleted`. **Sent to
Medusa:** batches with several entries, option `update`/`value_ids`, exclusive options, fractional quantities, import
and export. Checked by `zzzzzzzz-admin-products` and `scenarios/admin-product-batches.json`.

## Order rest: fulfillments, deliveries, guest transfer, transfer accept, and the refusals of cancel, credit lines, refunds

Code: [`admin/order_rest.rs`](../rust/app/src/admin/order_rest.rs) ([research](../rust/research/order-rest.md)).
`POST /admin/fulfillments`, `/admin/fulfillments/:id/shipment` and `/:id/cancel` with the manual provider; `POST
/admin/orders/:id/fulfillments/:fulfillment_id/mark-as-delivered` (the order's and the fulfillment's locks, a
`DELIVER_ITEM` version); `POST /admin/orders/:id/fulfillments/:fulfillment_id/cancel` (stock back, reservations raised or
recreated, a `CANCEL_ITEM_FULFILLMENT` version; only with in-memory locking); `POST /admin/orders/:id/transfer/guest` and
`POST /store/orders/:id/transfer/accept`. Orders with transactions, credit lines, adjustments, active changes, drafts or
kit variants go to Medusa. Refusals only: `POST /admin/orders/:id/cancel`, `/credit-lines`,
`/payment-sessions/authorize`, `GET /admin/orders/:id/shipping-options`, `POST /admin/payments/:id/refund`, `POST` and
`DELETE /admin/order-edits/:id/shipping-method(/:action_id)`. **Quirks kept:** delivery does not check the order's status;
a credit line on a canceled order is accepted. Checked by `zzzzzzzz-order-rest` and `scenarios/order-rest.json`.

## Small catalog writes: category products, buy rules, price list price deletions, level batches

Code: [`admin_catalog/catalog_small.rs`](../rust/app/src/admin_catalog/catalog_small.rs),
[`admin_pricing/pricing_batches.rs`](../rust/app/src/admin_pricing/pricing_batches.rs),
[`admin_inventory/level_batches.rs`](../rust/app/src/admin_inventory/level_batches.rs) ([research](../rust/research/catalog-small.md)).
Products added to or removed from a live category; buy rules created on a buy-get promotion; price list prices deleted
by `prices/batch` or by product, at most one live price of the list without rules; inventory level batches with at most
one operation. The tag, type, collection and option value routes were answered already and are now counted. **Sent to
Medusa:** creating and updating price list prices, several prices or levels in one request, every refusal. Checked by
`zzzzzzzz-catalog-small` and `scenarios/catalog-small.json`.

## RBAC routes (module not installed)

Code: [`rbac.rs`](../rust/app/src/rbac.rs) ([research](../rust/research/rbac.md)). The 24 `/rbac/*` endpoints and
`/admin/users/:id/roles(/:role_id)` are disabled while the RBAC module is not installed: an authenticated request gets
Express's `404 Cannot <METHOD> <path>` HTML page, answered here for a plain admin bearer token (no `rbac_role` table).
**Sent to Medusa:** its 401s, bodies its parsers refuse, and every request once the RBAC module is installed (a unit of
its own, planned in the research note). Checked by `zzzzzzzz-rbac`.

## Views, property labels, layout writes, index, audit logs, translation entities

Code: [`admin/settings_reads.rs`](../rust/app/src/admin/settings_reads.rs) ([research](../rust/research/admin-settings-reads.md)).
`/admin/views/*` and `/admin/property-labels/*`: with the `view_configurations` flag off every route answers `404 Route
not found`; the flag is read today from Medusa's `GET /admin/feature-flags` (cached 30 s), to be replaced by reading the
configuration itself. With the flag on, the label list and retrieve and the view configuration list, retrieve and active
are answered. `POST`/`DELETE /admin/layouts/:zone/configuration` in full, with the settings module's events.
`/admin/index/*`: `404` without the index module. `/admin/audit-logs` without the audit module: Express's HTML 404.
`GET /admin/translations/entities` for a type with no active settings. **Sent to Medusa:** feature flags, modules,
plugins, search and search indexes, translation settings, statistics and batches, view writes. Checked by
`zzzzzzzz-admin-settings`, `scenarios/layouts.json` and `scenarios/view-configurations.json` (both Medusas started with
`MEDUSA_FF_VIEW_CONFIGURATIONS=true` through the scenario's `medusa_env`).

## MFA writes, cloud auth, uploads, imports, exports, payment webhook (refusals)

Code: [`auth_mfa.rs`](../rust/app/src/auth_mfa.rs), [`admin/files_exports.rs`](../rust/app/src/admin/files_exports.rs)
([research](../rust/research/mfa-uploads.md)). Assumes the default auth module options (no `mfa.encryption_key`); a store
that changes them runs with `RUSTDUSA_AUTH=off`. The MFA routes answer `authenticate`'s 401s, the body's zod messages and
the refusals of a store where no factor can exist. `GET /cloud/auth` answers `{ enabled: false }`; `POST
/cloud/auth/users` its refusals. Uploads and imports without a multipart body, presigned URLs, chunked imports and the
customer export answer their 400s. `POST /hooks/payment/:provider` answers `400 Webhook Error: Payment provider pp_<x> is
not configured` for a provider that is not enabled. **Sent to Medusa:** multipart uploads, the file provider's reads and
deletes, every export, import confirmations, webhooks of enabled providers. Checked by `zzzzzzzz-mfa-uploads`.

## Authentication answers: Medusa's `authenticate` refusals, login/register/reset variants

Code: [`auth_answers.rs`](../rust/app/src/auth_answers.rs), [`auth_routes.rs`](../rust/app/src/auth_routes.rs), [`auth_reset.rs`](../rust/app/src/auth_reset.rs), [`auth_session.rs`](../rust/app/src/auth_session.rs) ([research](../rust/research/auth-answers.md)).

A middleware before every route answers the 401s of Medusa's `authenticate` where it runs first: every `/admin` route Medusa has (the global `authenticate("user", ["bearer", "session", "api-key"])`, after only the body parsers and CORS), the store routes that authenticate a customer (after the publishable key check), and the `/auth` routes with an `authenticate` (sessions, refresh, MFA, verification request, `POST /auth/emailpass/user`). The messages are Medusa's: `Unauthorized`, `MFA verification is required ...`, the hint for a secret key sent as Bearer. Tokens are judged as `jsonwebtoken` 9 does (any `HS*`, `nbf`, no `exp`, non-object payloads), Basic secret keys against the database (redaction, then scrypt). A refusal is answered only when Medusa's body parsers take the body and on a path Medusa routes (its CORS headers). Login and registration answer `emailpass` for any actor type, extra body keys, a query string, no body, and the refusals of other providers (`400 not_allowed` for `user`, the 401 "Unable to retrieve the auth provider" otherwise). Reset answers its zod 400s and an empty identifier; update answers `Invalid token` before reading the body. `DELETE /auth/session` answers the 401 for no session. **Sent to Medusa:** a session cookie, `Origin`, `JWT_PUBLIC_KEY`, `/rbac` and the routes loaded only with a module (audit logs, user roles), the two routes that opt out (`GET /admin/feature-flags`, `POST /admin/invites/accept`), and everything `authenticate` lets through. Checked by 79 recorded cases (`zzzzzzzzz-auth`) and the 163 earlier cases it now answers.

## Validation: the zod 400s of the admin writes

Code: [`validation.rs`](../rust/app/src/validation.rs), schemas generated by `tools/zod_schemas.js` from Medusa's own
`validators.js` ([research](../rust/research/validation.md)). A router layer runs, before any handler, what
`validateAndTransformBody` and then `validateAndTransformQuery` answer for 58 admin write endpoints (customers and their
addresses and groups, users, products, variants, their batches and inventory links, tags, categories, options,
inventory items and levels, stock locations, regions, tax rates, return reasons, shipping options and rules,
promotions and rule batches, service zones, payment capture): `400 invalid_data` with `formatError`'s message (three
issues, issues under array elements reported as required, unions, refinements, unknown keys in the body, nested
strict objects and the query). The endpoint is picked as Medusa's router does (`medusa-routes.json`, literal segments
first). A valid request goes on to its route untouched. **Sent to Medusa:** fields the generator does not model
(`booleanString`, transforms, dates, campaign budget refinements), a stock location name that is not a string (a
500), numbers JavaScript prints differently, `Object.prototype` keys, queries with escapes, brackets, dots or repeated
keys, cookies, bodies over 100kb. Checked by 5403 vectors recorded from Medusa's `zodValidator` (unit test) and
`zzzzzzzzz-validation`.

## Store cart refusals, and the cart writes past their first cases

Code: [`store/cart_depth.rs`](../rust/app/src/store/cart_depth.rs) ([research](../rust/research/cart-depth.md)), and the cart route modules. When a cart or payment route declines, `or_refuse` answers Medusa's refusal of the request in Medusa's order: no publishable key (400 `not_allowed`), the strict `authenticate` of `/customer` (401), the zod 400s of each body and of the query, then the workflow's own checks under the cart's lock: missing cart (`Cart id not found`), completed cart, missing line item, missing or unpublished variants, insufficient inventory, a token's missing customer, a shipping country outside the region, an unknown address id, an unknown shipping option, an invalid promotion code, a missing payment collection or session, and Medusa's 500s for promotions on a missing cart and sessions on a missing collection. The success ports also answer item metadata (create, merge), a repeated quantity, fractions, no-op cart updates (only `cart.updated`), a list of one shipping option with `data`, and a customer's token or an ignored body where the route never reads them; a malformed token counts as none. **Sent to Medusa:** a completed cart on `POST /store/carts/:id` and `/line-items/:line_id` (Medusa writes and compensates before its 400), a present but invalid key, tax lines, promotions, another region or email, several shipping options. Checked by `zzzzzzzzz-cart-depth` and `scenarios/cart-depth.json`.

## The order change core: one preview, beginning claims, exchanges and returns, claim items, inbound items

Code: [`order_changes.rs`](../rust/app/src/order_changes.rs) ([research](../rust/research/order-changes-core.md)). `previewOrderChange` is built in one place for `edit`, `return_request`, `return_receive`, `claim` and `exchange` changes whose actions are `ITEM_UPDATE` (a quantity), `RETURN_ITEM`, `RECEIVE_RETURN_ITEM`, `RECEIVE_DAMAGED_RETURN_ITEM` or `WRITE_OFF_ITEM` (amount `0`, `raw_amount` null, as `processAction_` leaves it), on orders the order reader takes; `GET /admin/orders/:id/preview` answers claims, exchanges and returns in progress. `POST /admin/claims`, `/admin/exchanges` and `/admin/returns` write the owner and its change and answer `{ order, <owner> }`, the order being `retrieveOrder` with no config (every column, items, shipping methods, credit lines, the active change with `order: { id }`, the totals). `POST /admin/claims/:id/claim-items` writes `WRITE_OFF_ITEM`s, its `:action_id` routes update (note, quantity) or remove them, and the inbound items of a claim or exchange without a return create the return (location from the item's only inventory level) and its `RETURN_ITEM`s, answering `{ order_preview, return }`. Bodies whose actions would not validate go to Medusa before anything is written (Medusa writes, then compensates). `apply_new_version` and the return guards now live in the core. **Sent to Medusa:** a change in progress on begin, outbound items, shipping methods, inbound items with a reason, metadata or location (or an owner that has its return), and every confirmation (new order versions, payment collections). Checked by `scenarios/order-changes-core.json` and `zzzzzzzzz-order-core`.

## Money on orders: credit lines, refunds, cancel, and the refusals of capture, payment collections, authorize

Code: [`admin/order_money.rs`](../rust/app/src/admin/order_money.rs) ([research](../rust/research/order-money.md)).
`POST /admin/orders/:id/credit-lines` (a confirmed `credit_line` change: a new version with the items, shipping rows and
credit lines copied, the new line with `metadata.created_in_version`, the summary worked out again from every
transaction), `POST /admin/payments/:id/refund` (the refund, the collection refreshed, a negative `order_transaction`,
and a credit line version for what the order did not owe back) and `POST /admin/orders/:id/cancel` (reservations
deleted with the reserved stock given back, an uncaptured payment canceled or a captured one refunded, a credit line
version also for 0, the collection and the order `canceled`). Answered with the system provider, a two-decimal
currency, one payment collection of at most one payment, at most one reservation and Medusa's in-memory locking. The
validators' 400s, unknown query keys, 404s and workflow checks of `POST /admin/payments/:id/capture`,
`/admin/payment-collections` (create, delete, sessions, `mark-as-paid`) and `/admin/orders/:id/payment-sessions/authorize`
are answered here; their successes stay in `payment_writes.rs` (authorize's with Medusa: the system provider never
leaves `pending`). The order reader now takes orders with transactions and credit lines. **Quirks kept:** no
`created_by`/`confirmed_by` on credit line changes; the summary's `credit_line_total` holds only the last change's lines;
the body's `metadata` is never stored on the line; a credit line on a canceled order is written; the cancel's refund
transaction names the payment, not the refund. **Sent to Medusa:** negative credit lines, refunds with
`idempotency_key`, refunds on canceled orders, other providers, several collections, payments or reservations.
Checked by `zzzzzzzzz-order-money` (31 cases) and `scenarios/order-money.json`.

## Draft orders in full and the order update's refusals

Code: [`admin/drafts.rs`](../rust/app/src/admin/drafts.rs), [`admin/draft_order_writes.rs`](../rust/app/src/admin/draft_order_writes.rs), [`admin/draft_orders.rs`](../rust/app/src/admin/draft_orders.rs), [`admin/order_lifecycle.rs`](../rust/app/src/admin/order_lifecycle.rs) ([research](../rust/research/drafts.md)). Every draft order body's zod 400s (`drafts::zod`: nested strict addresses, item lists and their variant-or-title refinement, paths like `items, 0, quantity`, at most three issues). `POST /admin/draft-orders/:id`: the refusals with `fields`, and the success for one property (`email`, `metadata` merged, `customer_id` or `sales_channel_id`) on a draft with no active change: the order updated, one confirmed `update_order` change, `order.updated`, the answer read by `query.graph`. `/convert-to-order`: a draft with no item and no shipping method becomes `pending` (`order.placed`, critical priority). `GET /:id`: an unknown query key's 400 and the 404; `DELETE /:id`: the 404 and, for an order that is not a draft, Medusa's generic 500. `POST /admin/orders/:id`: the body's 400s, the 404, a canceled order, a country that changes, an email the regex surely refuses; `/archive` and `/complete`: the module's 404, the refused statuses, complete's body 400s. **Quirks kept:** below an array zod's wrong type is written "Field '…' is required"; deleting a non-draft is a 500. **Sent to Medusa:** `POST /admin/draft-orders` (parallel lookups; a failure races a customer creation), addresses and `locale` in an update, several properties at once (Medusa's action `ordering` is not stable), converting drafts with items, the success of confirm, items, item actions, promotions and shipping methods. Checked by `zzzzzzzzz-drafts` and `scenarios/drafts-full.json`.

## List filters: filters, `q`, `order`, `limit=0` and `fields=*` on admin and store lists

Code: [`query_filters.rs`](../rust/app/src/query_filters.rs) ([research](../rust/research/list-filters.md)). The query string is parsed as Medusa's `qs.parse(..., { arrayLimit: Infinity })` (repeated keys, `key[]`, `key[$op]`). Each route's filter keys are taken as its zod validator declares them (string, string or array, `createOperatorMap` with `$eq/$ne/$in/$nin/$like/$ilike/$gt/$gte/$lt/$lte`, `booleanString`, enum arrays) and become the SQL MikroORM writes. `q` is the free text filter (each word `ilike` one searchable column) on entities without searchable relations. `order` is one plain column without ties. `limit=0` answers no rows and the count. `with_deleted` is validated and ignored where the route passes only the pagination. A bare `fields=*` adds nothing. Used by admin customers, users, locales, tax rates, product tags, product options, payments, orders, draft orders, claims, products, order line items and promotion rule value options, and by store orders, product variants, products/:id and shipping options. **Sent to Medusa:** `q` over searchable relations (orders, draft orders, products, variants), filters through links or relations, `$and`/`$or`/`$re`/`$contains`, `order` on relations, json or numeric columns or with ties, `with_deleted` where honored, and every value Medusa's validator refuses. Checked by `zzzzzzzzz-list-filters` (73 cases) and 43 existing cases now answered in Rust.

## RBAC with the module installed (not ported)

> **RBAC with the module installed** (not ported). The reference can start with the RBAC module (`MEDUSA_RBAC=true` in `reference/medusa-config.ts`; scenarios ask for it with `"medusa_env": {"MEDUSA_RBAC": "true"}`, run on a template migrated by `tools/ref-migrate.sh`). The module is Medusa Enterprise Edition and loads only with a Medusa license key covering `rbac` (`MEDUSA_LICENSE_KEY`); without one such scenarios are skipped. With the module installed, rustdusa forwards every admin and `/rbac` request (`admin::rbac_installed`). See `rust/research/rbac.md`.

## Medusa's configuration read by rustdusa: feature flags, plugins, search indexes, translation settings and statistics, view and label writes

Code: [`config.rs`](../rust/app/src/config.rs), [`admin/configuration.rs`](../rust/app/src/admin/configuration.rs), [`admin/view_writes.rs`](../rust/app/src/admin/view_writes.rs) ([research](../rust/research/config.md)). rustdusa reads Medusa's configuration from the JSON file `reference/src/scripts/dump-config.ts` writes (`RUSTDUSA_MEDUSA_CONFIG`) and resolves each feature flag itself as `registerFeatureFlag` does (the `MEDUSA_FF_*` variable, then `featureFlags`, then the default); it no longer asks Medusa. `GET /admin/feature-flags` (no authentication), `GET /admin/plugins`, `GET /admin/search-indexes` and the 404s of `DELETE /admin/search-indexes/:id` while the search module defines no index, `GET /admin/translations/settings`, `GET /admin/translations/statistics` (one locale, one entity type), `GET /admin/translations/entities` of active types (rows and their translations filtered to the active fields). With `view_configurations` on: property label create, update, delete and single-item batches, view create (the raw body is stored, `set_active` sets the user preference) and delete, with the settings module's events (a view delete's event has no group: the route calls the module directly). **Sent to Medusa:** `GET /admin/modules` (Medusa lists module keys in load-completion order, which changes between starts), `GET /admin/search`, reindex, view updates and `POST .../active`, views entities and columns, translation batches, every 400/401 and refusal. Checked by `zzzzzzzzz-config` and `scenarios/config-views.json` (both Medusas and rustdusa started with `MEDUSA_FF_VIEW_CONFIGURATIONS=true`).

## Files and background work: local uploads, customer export, delayed webhook events, MFA key

Code: [`admin/files_exports.rs`](../rust/app/src/admin/files_exports.rs), [`background.rs`](../rust/app/src/background.rs),
[`auth_mfa.rs`](../rust/app/src/auth_mfa.rs) ([research](../rust/research/files-background.md)). With `RUSTDUSA_FILE_DIR`
(the local file provider's directory, `reference/static` in the checker), multipart uploads of `files` with plain names are
written as `<Date.now()>-<name>`, and `GET`/`DELETE /admin/uploads/:id` read and remove them (404 `File with key <id> not
found`; a delete always answers `deleted: true`). The import confirmations answer `404 Transaction <id> could not be
found.` when no `workflow_execution` row exists. `POST /admin/customers/export` (no filter or one `email`, customers without
orders) answers `202 { transaction_id }` and writes the JSON or CSV file (json-2-csv's flattening and CSV-injection
stripping), the `feed` notification and its two events in the background. An enabled payment provider's webhook answers
`200 OK` and adds `payment.webhook_received` with BullMQ's `addDelayedJob` (delay 5000, attempts 3). `AUTH_MFA_ENCRYPTION_KEY`
(read by `defineConfig`) is read by rustdusa too: with a key, TOTP enrolment goes to Medusa; a second active factor is refused
here. **Sent to Medusa:** other upload bodies or queries, product/order/inventory exports, customer exports with orders or
other filters, imports and waiting confirmations, MFA enrolment and verification with a key. Checked by `zzzzzzzzz-files`,
`scenarios/files-background.json` (files compared through `compare_files`, `Date.now()` blanked) and
`scenarios/auth-mfa-key.json` (`medusa_env`).

## Order change confirmations: the return request, and the validation and refusals of every change route

Code: [`order_changes.rs`](../rust/app/src/order_changes.rs), [`admin/return_writes.rs`](../rust/app/src/admin/return_writes.rs) ([research](../rust/research/order-confirmations.md)). `POST /admin/returns/:id/request` (`confirmReturnRequestWorkflow`) is answered in Rust for a return of its own (no claim, exchange or refund amount) with no return items yet, whose order has exactly one active change: the return's `return_request` holding only unapplied `RETURN_ITEM` actions. The order must have no transaction, credit line or adjustment, the pending amount must be whole, and the order must have no active payment collection or a single `authorized` one with nothing captured. Rust works out the preview first (the answer's `order_preview`), then writes the return items, sets the return to `requested`, confirms the change, marks its actions applied and writes the new order version (items, shipping rows, summary, `version`, with the module's `created`/`updated` events). It publishes `order.return_requested`, then cancels the authorized collection (status `canceled`, uncaptured payments get `canceled_at`) and creates a `not_paid` collection for the pending amount: the new total less the requested return totals. The answer is `{ order_preview, return }`. The zod 400s of every claim, exchange, return and order edit write are answered by `validation::layer`. Refusals accept a plain `fields` query; order edit routes ignore the query, as Medusa does. Beginning a claim, an exchange or a return on an order with an active change answers Medusa's 400 and spends one value of the owner's `display_id` sequence, as Medusa's compensation leaves it. `POST /admin/order-changes/:id` answers the 404 of a missing change whatever the body. `GET /admin/orders/:id/preview` answers its query 400 and `Order with id: <id> was not found`; a query naming `version` is forwarded. Claim, exchange and order edit confirmations, the receive confirmation and outbound items stay Medusa's.


## Workflow executions: `run`, `subscribe`, timestamps, list filters

Code: [`admin/workflow_executions.rs`](../rust/app/src/admin/workflow_executions.rs), [`admin/workflow_execution_writes.rs`](../rust/app/src/admin/workflow_execution_writes.rs), [`worker/subscribers.rs`](../rust/app/src/worker/subscribers.rs) ([research](../rust/research/workflows.md)). `POST /admin/workflows-executions/:workflow_id/run` answers `404 not_found Workflow with id "<id>" not found.` for an id `MedusaWorkflow` does not register (the deployment's ids are dumped into `medusa-config.json` as `workflows` by `dump-config.ts`); the validators' 400s of `run` and `steps/*` come from `validation::layer` (`WORKFLOW_RUN`, `WORKFLOW_STEP`), and `steps/*` ignore a query string as Medusa does. Both `subscribe` routes of an unregistered workflow never answer, as Medusa's stream sends nothing (not even the head) until an event. The executions' `created_at`/`updated_at` (`timestamp without time zone`) are read in the local time zone as `postgres-date` reads them in Node (three fraction digits), and the list takes `workflow_id`, `transaction_id` and `state`. With `RUSTDUSA_WORKER=on`, `order.created` with an `order.email` writes the `notification` row and marks it `failure` when no enabled provider has the `email` channel. **Sent to Medusa:** running a registered workflow, the streams of a registered workflow (the Redis engine publishes only async flows' events to other instances), list `q` (with another filter Medusa answers 500: `prepareFilters` passes the original `q` on as a column), `created_at`, `order`, `with_deleted`, a `0` limit, a local time in a daylight saving gap, and notifications with an `email` provider. Checked by `zzzzzzzzzz-workflows`, `tools/workflows-check.sh` (streams and timestamps in two time zones) and `tools/subscribers-check.sh`.


## Exports: products, inventory items, orders, customers with orders

Code: [`admin/exports.rs`](../rust/app/src/admin/exports.rs), [`background.rs`](../rust/app/src/background.rs) ([research](../rust/research/exports.md)). `POST /admin/products/export`, `/admin/inventory-items/export` and `/admin/orders/export` (no query, no body or a JSON object, with `RUSTDUSA_FILE_DIR`, the bus and one `feed` provider) answer `202 { transaction_id: "auto-<ULID>" }`. The rows are read before the answer; the CSV file (`private-<ms>-<ms>-<kind>-exports.csv`), the `feed` notification (`Product export`, `Inventory export`, `Order export`) and its two events are written in the background. Roots come by `id`, as `applyDefaultOrdering` orders every module list without an order; pages of 50. Products are one row per variant (`normalizeForExport`, the header being every key of every row), read by the admin product reader; inventory items are one row per linked variant with per-location quantities (locations sorted by name), each page with its own header; orders are `normalizeOrderForExport` rows read by the order reader (`gift_card_total` and `refunded_total` dropped by its JSON round trip). Dates of the product and inventory exports are `Date.prototype.toString()` in Medusa's local zone (UTC and `America/Lima` only). A key that is a leaf in one row and an object in another gets both the `JSON.stringify` column and the expanded ones. `POST /admin/customers/export` now also exports customers with orders (`orders` with `total`, then `customer_id`). **Sent to Medusa:** filters, `fields` and any query on the exports, region-rule or price-list prices, items with several variants, location names outside ASCII letters, digits and spaces, other time zones, draft orders under a customer, whatever the product or order reader declines, product imports and their confirmations. Checked by `zzzzzzzzzz-exports` and `scenarios/exports.json` (files compared through `compare_files`, `Date.now()` and run-dependent `toString` dates blanked).


## MFA with an encryption key, login challenges; the rest of users, invites, API keys and auth

Code: [`auth_mfa_key.rs`](../rust/app/src/auth_mfa_key.rs), [`auth_mfa.rs`](../rust/app/src/auth_mfa.rs), [`admin/users_writes.rs`](../rust/app/src/admin/users_writes.rs), [`auth_verification.rs`](../rust/app/src/auth_verification.rs), [`auth_reset.rs`](../rust/app/src/auth_reset.rs) ([research](../rust/research/auth-mfa.md)). With `AUTH_MFA_ENCRYPTION_KEY` (the default auth module's `mfa.encryption_key`) Rust enrols TOTP factors (a 20-byte base32 secret encrypted with AES-256-GCM under SHA-256 of the key, `v1:iv:tag:ciphertext`; Medusa reads Rust's and Rust reads Medusa's), verifies them (RFC 6238, SHA-1, 6 digits, ±1 step), disables them (policy `session`), lists a single factor, generates recovery codes (hex groups, `scrypt-kdf` hashes, old ones hard-deleted) with Medusa's events, answers the login of an identity with an enabled factor (`mfa_required`, the challenge, the actorless token) and verifies its own challenges (TOTP or recovery code, attempts, expiry, the token with `mfa_challenge_completed_at`). Challenges live in memory, as in Medusa's default in-memory cache module: a challenge Rust did not make goes to Medusa. A token whose challenge was completed now passes every `authenticate` here (`auth::mfa_passed`). Users and invites answer the errors that write nothing (a missing user on update, a missing user or invite on delete with only the workflow event, a missing invite on resend, an invite for a user's email, the accept route's 401); `POST /admin/invites` has its zod schema in `validation.rs`; revoking a missing API key answers `{}` for any `revoke_in`. Verifications answer their zod 400s, the 500 of an unregistered provider and the 404 of an identity that does not exist; reset answers another provider for a non-`user` actor (201) and zod messages for arrays and objects; the callback of another provider its 401; `GET /auth/session` Express's 404 page. **Sent to Medusa:** several factors of one identity (no ORDER BY), a challenge made by Medusa, a factor secret Rust cannot decrypt, other MFA options (providers, TOTP settings, disable policy `challenge`), a session cookie, `Origin`, Basic secret keys on lists, repeated verification requests. Checked by `scenarios/auth-mfa-flow.json` (43 steps, 42 answered by Rust), `scenarios/auth-mfa-key.json` (11/11) and `zzzzzzzzzz-mfa` (22 cases).


## Configuration: search, reindex, translation batches, the active view

Code: [`admin/configuration.rs`](../rust/app/src/admin/configuration.rs), [`admin/translation_writes.rs`](../rust/app/src/admin/translation_writes.rs), [`admin/view_writes.rs`](../rust/app/src/admin/view_writes.rs) ([research](../rust/research/config.md)). `GET /admin/search` with the search module installed and no index: for an `entity` list of the 15 search entities whose `query.graph` is the plain one, each group is a `query.graph` of the entity's fields with `q` over its searchable columns (white-space tokens, `ilike`), `id` order, `take` 20 by default; a repeated name repeats its group, and the first unknown name is the fallback's 404. The search of all 22 entities, `order`, `product`, `product_variant`, `product_category`, `inventory_item`, `promotion`, `price_list` and the validator's 400s go to Medusa. `POST /admin/search-indexes/:id/reindex` for an index the options do not define: the 404 of `reindexSearchIndexesWorkflow`'s first step, nothing written; `GET`/`DELETE /admin/search-indexes` ignore the query. `POST /admin/translations/batch`: an empty batch, one create (locale normalized, `translated_field_count` from the active settings, `translation.translation.created` and `translation.created`, the answer filtered to the active fields), the duplicate's 400, deletes of ids that do not exist (`translation.deleted` per id), and the 404 of updating a missing id; several items and changes to existing translations go to Medusa. `POST /admin/translations/settings/batch`: an empty batch, deletes of missing ids, `validateSettings`' 400s, the duplicate's 400, and one update of a type with no live translations (`translation.translation-settings.updated`). `POST /admin/views/:entity/configurations/active` with `view_configurations` on: clearing or setting the user's `active_view.<entity>` preference (events without a group; the same value writes nothing). Translation statistics take any number of locales and entity types (a repeated locale shows once but counts in `expected`), the settings read answers its 400s, entities take `id` and answer the missing `type` 400, `GET /admin/translations` filters by `reference_id`, `reference`, `locale_code` and goes to Medusa while any stored translation would be filtered by the module. Layouts: `id`/`zone` filters, query ignored, raw widgets stored. The body 400s of layouts, the translation batches and reindex are `crate::validation`'s. `GET /admin/modules` has no route: Medusa lists modules in load-completion order, which changes between starts.


## Admin catalog depth: refusals, category ranks and parents, the category read that writes

Code: [`store/categories.rs`](../rust/app/src/store/categories.rs) and the admin catalog modules ([research](../rust/research/admin-catalog-depth.md)). The admin catalog routes now answer Medusa's own refusals: unique-index 400s (`<Table> with <column>: <value>, already exists.`) on tag/type values, collection/category handles, global option titles and product handles; the 404s of updates on ids that are not live; deletes of ids with no row (`200` with only the workflow's event); a category update on a missing id (`200 {}`, no event); category deletes (404, 400 `not_allowed` with children) and a missing parent (500 `invalid_argument`); option refusals (unknown-value rank, option or value in use); product creates without options or with an invalid handle; variants whose option combination exists or whose product does not. Category creates and updates rerank siblings and move categories between parents (`mpath`; a category with descendants is forwarded). `GET /store/product-categories` and `/admin/product-categories` with `fields` replacing the defaults and asking for both `*parent_category` and `*category_children` write `updated_at` on the page's rows (Medusa's ORM flush) and are answered with that write. Product creates that fail after writing their options (missing option, unknown value, SKU taken) are left to Medusa, which keeps those rows.


## Customers, inventory and logistics depth: list filters, database refusals, writes that find nothing

Code: [`inventory_depth.rs`](../rust/app/src/inventory_depth.rs) ([research](../rust/research/inventory-depth.md)). The admin lists of customer groups, customer addresses, return and refund reasons, regions, tax regions and shipping profiles take their validators' filters and `q` (`query_filters.rs`), with `$re` on text columns, indexed arrays and `normalizeQuery`'s comma split of one-element arrays, `booleanString` in any case; one filter of a refused shape is answered with zod's 400 as `formatError` writes it. `fields=*` on retrieves drops the planner's empty root expand; `order` on stock locations and tax regions is taken when the column has no ties; an unsigned `connect.sid` on the admin customer lists is answered by the bearer token (express-session saves nothing). Writes answer Postgres' unique and foreign key violations as the modules' `dbErrorMapper` does (the same insert tried in a transaction and rolled back): taken emails, group names, skus, levels, default tax rates, tax regions, profile names, fulfillment set and zone names; references to rows that do not exist. Module and route errors are answered before anything is written: `Stock locations with ids: … was not found`, `Item … is not stocked at location …`, the level DELETE's 404 and `not_allowed` refusals (also in the level batches), region country and payment provider checks, `RefundReason with id "…" not found`, the return reason update's 500, `FulfillmentSet with id: … was not found`, shipping option rule refusals. Deletions and updates that find nothing (customers, groups, reasons, addresses of another customer, stock locations, links) are answered with what Medusa publishes (often nothing). Left to Medusa: dates Postgres refuses, `order` on `metadata` or relations, `$and`/`$or`, the `groups` filter, several taken countries, the product list of a profile deletion (physical order), decimal level quantities, shipping option creation errors, multi-operation level batches. Schemas for customer groups, refund reasons, reservations, tax regions and shipping profiles were added to `tools/zod_schemas.js` and `validation::layer`.


## Store depth: the refusals of the Store API reads, returns and customer writes

Code: [`store/store_depth.rs`](../rust/app/src/store/store_depth.rs) ([research](../rust/research/store-depth.md)). When a store read, `POST /store/returns` or `POST /store/customers(/me)` declines, Medusa's refusal is answered in Medusa's middleware order: no publishable key (400 `not_allowed`), the query's zod 400s (`createSelectParams`/`createFindParams` and each route's keys: unknown keys, required `cart_id`/`region_id`, `booleanString`'s `Invalid input`, `parseInt` NaN on `limit`/`offset`, up to three issues), the body's zod 400s (`StorePostReturnsReqSchema`, `StoreCreateCustomer`, `StoreUpdateCustomer`, generated), the pricing context of the product routes (`Missing required pricing context…`, `Region with id … not found…`), then the routes' own answers: `Order id not found`, the variant, product, tag and type 404s, the payment providers' empty `region_id` (400) and an order `status` outside `order_status_enum` (500). Also answered: a customer's token on order, product and variant reads without prices, return reasons with `limit=0` and `order`, payment providers ordered by the link's `id`, customer creation's missing identity (404) and existing account (422), a token with an actor on creation (400), and an update of the logged-in customer that changes nothing (only `customer.updated`). **Sent to Medusa:** writes on completed carts, product tags and types with their `*products`, prices with a customer token, `order` other than `id` or fields past `storeRelationsLimit` (3), product filters beyond the first keys, a cart's pricing context. Checked by `zzzzzzzzzz-store` (51 cases) and 36 existing cases now answered in Rust.


## Pricing, promotions and admin orders past their first cases

Code: [`admin_pricing/pricing_depth.rs`](../rust/app/src/admin_pricing/pricing_depth.rs), [`admin/order_refusals.rs`](../rust/app/src/admin/order_refusals.rs) ([research](../rust/research/pricing-depth.md)). The zod 400s of the campaign, price list (create, update, products, prices batch), order transfer, transfer to guest and fulfillment bodies and of the rule type query, generated from Medusa's validators (zod v4's length checks also run after a wrong type). Before any write, on requests the generated schemas surely pass: the not founds each route or workflow reads first (campaign update and promotions, promotion update, rules batches, price list update, prices batch and products, `GET /admin/orders/:id`, transfer order and customer, fulfillment order), the transfer request's refusals (canceled order, guest customer, own customer), buy rules on a standard promotion and empty rule attributes when the failed batch has no rule to re-add, an empty rules batch (`promotion.rules_updated`), the products route's empty `remove`, a promotion code another live promotion has and a percentage out of range. Reads: the generic 500 of `target_rules`/`buy_rules` and of a lone `value=` on rule value options, product values with `index_engine` off, `q` on currencies, filters and `q` on the promotion and campaign lists, `sales_channel_id` on admin orders, an empty price list page with `order`. **Quirks kept:** a failed rules batch re-creates every rule of its type (refusals answered only when there is none); `value=` is not renamed and filters a column the entity lacks. **Sent to Medusa:** batches whose parallel branches race (rules with `update`, prices naming a variant without a price set or deleting a live price), filters through relations, promotion lists reading rules with several values, transfer to guest with several customers on one email, the admin order `version`. Checked by 69 recorded cases (`zzzzzzzzzz-pricing`) and 43 existing cases now answered in Rust.


## Infrastructure: scenario events, one validator, locking-postgres, order tax lines

Code: [`validation.rs`](../rust/app/src/validation.rs), [`store/orders.rs`](../rust/app/src/store/orders.rs), `tools/scenario_diff.py` ([research](../rust/research/infra.md)). Scenario events: Medusa's order module runs two `@EmitEvents` methods at once on one message aggregator (`cancelClaim`, `cancelReturn`, `cancelExchange`, `receiveReturn`), so a batch of module events can be staged twice in one workflow group, on either side. `tools/scenario_diff.py` reads `EVENT_LOG.raw` (full metadata, written by `record-events.ts`) and leaves out only a batch that exactly repeats an earlier one of the same process, group and module, and only beyond the other side's count. It reports how many, and it prints count differences as a multiset with their steps. Validation: the draft order, order, MFA, upload, product import and customer export routes validate with generated schemas through `validation::check` (`drafts::zod` and `auth_mfa::zod` removed). Locking: `RUSTDUSA_LOCKING=postgres` takes `@medusajs/locking-postgres`'s `locking` row with its own owner and `acquireLockStep`'s loop, and forwards past the timeout (Medusa then answers that provider's 500). Orders: line item and shipping method tax lines are read as Medusa serializes them, when each owner's rows are stored in id order; adjustments still decline, and so does an order change preview of an order with tax lines. `DELETE /admin/draft-orders/:id` answers drafts whose items have tax lines or adjustments, which the foreign keys cascade.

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
