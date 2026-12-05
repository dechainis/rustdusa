# Updating a cart

What `POST /store/carts/:id` does: Medusa's `updateCartWorkflow`. Ported in
`rust/app/src/store/cart_update.rs` for the case below; the rest declines.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/store/carts/[id]/route.js`, `.../carts/validators.js` (`UpdateCart`,
  `StoreUpdateCart`), `.../carts/middlewares.js`
- `core-flows/dist/cart/workflows/update-cart.js` (with `prepareCartToUpdateStep`),
  `workflows/refresh-cart-items.js`, `workflows/update-cart-promotions.js`,
  `workflows/refresh-cart-promotion-adjustments.js`, `workflows/refresh-cart-shipping-methods.js`
- `core-flows/dist/cart/steps/find-or-create-customer.js`, `find-sales-channel.js`,
  `validate-sales-channel.js`, `update-carts.js`, `validate-cart.js`,
  `update-cart-items-translations.js`
- `cart/dist/services/cart-module.js` (`updateCarts`), `cart/dist/models/cart.js`
- `utils/dist/modules-sdk/medusa-internal-service.js` (`update`: the metadata merge),
  `utils/dist/common/merge-metadata.js`, `utils/dist/common/is-email.js`,
  `utils/dist/dal/mikro-orm/mikro-orm-repository.js` (`update`: `assign` with
  `mergeObjectProperties`), `utils/dist/modules-sdk/create-medusa-mikro-orm-event-subscriber.js`
- `customer/dist/services/customer-module.js` (`createCustomers`)

## The route

- Body (zod 4, `.strict()`, plus `additional_data`): `region_id` (string), `email` (zod `email()`,
  or null), `billing_address` / `shipping_address` (an address, optionally with `id`),
  `sales_channel_id` (string or null), `metadata` (record or null), `promo_codes` (string array),
  `locale` (string or null). Any other key is a 400. Query: `fields`, as a cart read.
- No `ensurePublishableKeyAndSalesChannelMatch` on this route (it is on `POST /store/carts`): a
  new `sales_channel_id` is not checked against the publishable key's channels.
- Runs the workflow, then answers the cart as `GET /store/carts/:id` would (`refetchCart`).

## The workflow, in order

1. Locks the cart id (locking module, 2 s timeout, 10 s ttl).
2. Reads the cart: `id, email, customer_id, sales_channel_id, locale, shipping_address.*,
   region.*, region.countries.*` (404 when missing).
3. `validateCartStep`. Quirk: `completed_at` is not among the fields read, so this check never
   fires here; a completed cart only fails later, in `updateCartPromotionsWorkflow`'s own
   `validateCartStep`, after the cart was updated (then compensated).
4. In parallel:
   - `findSalesChannelStep(input.sales_channel_id ?? cart.sales_channel_id)`: the channel, or
     the store's default channel when the id is null/undefined; a disabled channel is a 400
     (`Unable to assign cart to disabled Sales Channel`). `validateSalesChannelStep` then
     requires one.
   - `findOrCreateCustomerStep({ customerId: cart.customer_id, email: input.email ?? cart.email,
     hasAccount: false })`. With neither, nothing. With a customer id, the customer is retrieved
     (404 if gone). With an email (lowercased by `validateEmail`): the cart's customer if any,
     else the first guest (`has_account = false`) with that exact email; a registered customer is
     returned as is; a guest with another email is replaced by a guest with this one; if none
     exists, **a guest customer is created** (`customer` row: id, email, `has_account` false;
     event `customer.customer.created`).
     Quirk: this runs even when the body has no email. A cart with an email and no customer gets
     a guest customer created for its old email on, say, a metadata change, and the cart is not
     linked to it (step 7 only links when the body has an email).
5. With `region_id`: the region with its countries (404 if missing).
6. `taxRelevantAddressChanged`: a `shipping_address` whose id, country (case-insensitive),
   province, postal code or city differs from the current one.
7. `prepareCartToUpdateStep` builds the update: the body (without `promo_codes` and
   `additional_data`), plus `currency_code` and `region_id` of the region (the new one, else the
   cart's; so a cart whose currency differs from its region's gets its region's currency on any
   update). Then:
   - a shipping address with a country: the country must be in the region (400 otherwise);
     without a country and without `id`, in a region of one country, that country is set;
   - a new region: with one country the shipping address becomes `{ country_code }` only, and a
     shipping address without a country becomes `null` (removed);
   - with an email in the body and a customer from step 4: `customer_id` is that customer, and
     the email is the body's for a registered customer, the customer's (lowercase) for a guest;
   - with `sales_channel_id` in the body: the found channel's id.
8. `validate` hook.
9. A new region (different from the cart's) emits `cart.region_updated`.
10. In parallel: `updateCartsStep` and the event `cart.updated` (always).
    `updateCartsStep`: addresses with an `id` are updated in place (`updateAddresses`), then
    `updateCarts`. Addresses without an id are created by the ORM as new `cart_address` rows
    (the cart's `shipping_address_id` / `billing_address_id` point to them). The metadata is
    merged (`mergeMetadata`: the cart's keys, then the new ones; a key set to `""` is removed),
    except an empty object, which `isPresent` skips and `assign` then merges into the current
    value (no change), and `null`, which clears the column. MikroORM writes only the columns
    that changed, plus `updated_at`; the cart module's own event `cart.cart.updated` comes from
    the ORM's `afterUpdate`, so **no UPDATE means no `cart.cart.updated`** (but `cart.updated`
    is still published).
11. A new region: line items with `is_custom_price` are deleted.
12. `refreshCartItemsWorkflow`, forced when the region is new, the locale changes or the
    address changed for taxes:
    - forced: every item is re-priced (`getVariantsAndItemsWithPrices`, `updateLineItemsStep`)
      and the tax lines recomputed (`updateTaxLinesWorkflow`: the tax module, needs a country);
    - always: `updateCartPromotionsWorkflow` with the body's `promo_codes` (or the cart's
      current codes), action REPLACE: computes the promotion actions (automatic promotions
      included), removes and creates item and shipping adjustments, replaces the
      `cart_promotion` links, refreshes shipping methods (their prices and validity);
    - with a new locale: the items' titles are translated (`updateCartItemsTranslationsStep`);
    - always: `refreshPaymentCollectionForCartWorkflow` (the payment collection's amount, its
      sessions).
13. `cartUpdated` hook, lock released.

## Seen in the recorded cases

- `writes-012-cart-set-email` (email on a cart with items, no customer): one new `customer`
  row, the cart row with `email`, `customer_id`, `updated_at`; events
  `customer.customer.created`, `cart.cart.updated`, `cart.updated`.
- `zz-cart-update-*`: metadata set and merged (cart row only; `cart.cart.updated`,
  `cart.updated`); metadata that changes nothing and `metadata: {}` (row untouched, only
  `cart.updated`); a new email with metadata (customer row, cart row, three events); the same
  region again and `promo_codes: []` on a cart without promotions (row untouched, only
  `cart.updated`); 400 for an invalid email or an unknown key; 404 `Cart id not found: <id>`.
- A completed cart answers 400 `Cart <id> is already completed.` **after** the cart was
  updated and compensated: the row comes back with its old values but a new `updated_at`, and
  no event is published (`zz-cart-update-014-completed-cart`).

## Addresses

What `shipping_address` and `billing_address` do (sources above, plus
`utils/dist/common/get-selects-and-relations-from-object-array.js`, `common-validators/common.js`
(`AddressPayload`) and `cart/dist/models/address.js`). Checked by `scenarios/cart-address.json`
and `zz-taxes-addresses-*`.

- The body's address is `AddressPayload` (`first_name`, `last_name`, `phone`, `company`,
  `address_1`, `address_2`, `city`, `country_code`, `province`, `postal_code`: strings or null;
  `metadata`: a record or null) merged with an optional `id`. Quirk: `.merge()` drops
  `.strict()`, so an unknown key in an address is **stripped, not refused**: `{ "street": "x" }`
  creates an empty address row (200). `null` for the address itself is a 400.
- Without an `id`, each address is a **new `cart_address` row** with the fields given (the rest
  `null`, `metadata` as given, `{}` included), created with the cart's update, and the cart's
  `shipping_address_id` / `billing_address_id` point to it. The old row stays as it was,
  unlinked, even when the new address is identical. Event `cart.address.created` (the cart
  module's, `object: "address"`) per row; seen in Medusa's log billing before shipping.
- With an `id`, `updateCartsStep` updates that address in place (`updateAddresses`; 404
  `Address with id "<id>" not found` when it does not exist). Not ported.
- A shipping `country_code` must be one of the region's countries, **compared as given**
  (`iso_2` is lower case): `DE` is a 400 `Country with code DE is not within region Europe`. The
  billing address is not checked at all and is stored as given (`FR` stays `FR`). A shipping
  address without a country in a region of one country gets that country.
- `updateCartsStep` walks the update data (`getSelectsAndRelationsFromObjectArray`) to choose
  what to read before updating: a `null` directly inside an array anywhere in it (in `metadata`
  of the cart or of an address) throws `Cannot convert undefined or null to object`, a 500,
  after which the workflow is compensated. The port refuses such arrays in every metadata.
- `taxRelevantAddressChanged` (the forced refresh): a shipping address whose country (lower
  case; a `null` country does not count), province, postal code or city is given (`null`
  included) and differs from the current address's (when the cart has none, any of them given).
  Forced, every item is priced again (`updateLineItemsStep` writes only what changed: an item
  whose own fields and price come back the same is not touched, and no event is published for
  it) and the tax lines are recomputed ([taxes.md](taxes.md)). A billing address, or a shipping
  address with only names, phone, company or address lines, does not force anything.

Seen (`cart-address` scenario and a lab run): a German address on a cart with one item of a
plain price, in the fixture (tax regions without rates): one `cart_address` row, the cart row
(`shipping_address_id`, `updated_at`), no change on the item, no tax line; events
`cart.address.created`, `cart.cart.updated`, `cart.updated`. With an email as well: the guest
customer first (`customer.customer.created`). With both addresses: two rows, two
`cart.address.created`.

## The customer when the body has no email

`findOrCreateCustomerStep` runs with the cart's `customer_id` and the cart's email:
- no customer and no email: nothing;
- no customer but an email: the first guest with that email, else **a new guest** (not linked);
- a customer (404 if it is gone): kept when it is registered (`has_account`) or its email is the
  cart's email in lower case (`validateEmail`, which also throws on an invalid email); otherwise
  the first guest with the cart's email, else a new guest. Without an email in the body the cart
  is not relinked.

## Ported

A request is answered in Rust when it is anonymous, JSON, its body holds any of `email`,
`metadata`, `shipping_address`, `billing_address` and nothing else, and:
- the email is plain (letters and digits joined by `._+-`, a domain of plain labels, a final
  label of letters) and no live customer has it (any case); the cart then has no customer;
- without an email: the cart has no email and no customer, or its customer is live and either
  registered or a guest with the cart's email (lower case, plain);
- the metadata is a non-empty object of strings without NUL, booleans, nulls, safe integers,
  and arrays/objects of those (no `null` directly in an array), no `__proto__`; the cart's
  current metadata is of the same kind; with nothing else in the body, the merge must change
  something;
- an address is a non-empty object of the keys above, without `id`, strings without NUL or
  `null`, a metadata as above or `null`, and not an empty country; a shipping country is one of
  the region's, as given; a shipping address without a country is not in a region of one
  country;
- the cart is open, has no locale, its region and sales channel are live (the channel enabled),
  its currency is its region's, and its shipping address, if any, is live;
- no shipping method, payment collection, promotion, item adjustment or item tax line on the
  cart, and no automatic promotion in the store (so the promotions and payment refresh write
  nothing);
- when the shipping address forces the refresh: every live item has a variant of a published
  product, no custom or compare-at price, a metadata, the product's id and gift card flag, no
  `null` field the variant would fill in, and the variant's one plain price for its quantity
  gives back its `unit_price`, `raw_unit_price` and `is_tax_inclusive`; the cart has no live tax
  line (deleted items included), and the new country has no rate ([taxes.md](taxes.md)).

Then: the guest customer (for an email), the address rows, one UPDATE of the cart (`email`,
`customer_id`, `metadata` as merged, `shipping_address_id`, `billing_address_id`,
`updated_at`), and the events `customer.customer.created` (with an email),
`cart.address.created` (billing, then shipping), `cart.cart.updated`, `cart.updated`, in one
transaction that locks the cart row.

## Left to Medusa

`region_id` (region change, re-pricing, custom-price deletion), addresses with an `id`, tax
lines that would be written or removed (any rate for the shipping country), items that the
re-pricing would change, `sales_channel_id`, `promo_codes` (the promotion module), `locale`
(translations), `additional_data`, `null` values, `{}` metadata, a metadata that would not
change the row, an email a customer already has (linking an existing guest or registered
customer), an email on a cart with a customer, a customer Medusa would replace, and everything
the refresh would write.

Open: the lock (as in [add-to-cart.md](add-to-cart.md)).
