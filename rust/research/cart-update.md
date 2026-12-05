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

## Ported

A request is answered in Rust when it is anonymous, JSON, its body is `{ email }`,
`{ metadata }` or both, and:
- the email is plain (letters and digits joined by `._+-`, a domain of plain labels, a final
  label of letters) and no live customer has it (any case);
- the metadata is a non-empty object of strings without NUL, booleans, nulls, safe integers,
  and arrays/objects of those, no `__proto__`; the cart's current metadata is of the same kind;
  without an email, the merge must change something;
- the cart is open, has no customer, no shipping or billing address, no locale, its region and
  sales channel are live (the channel enabled) and its currency is its region's; without an
  email in the body it has no email either;
- no shipping method, payment collection, promotion, item adjustment or item tax line on the
  cart, and no automatic promotion in the store (so the refresh writes nothing).

Then: the guest customer (for an email), one UPDATE of the cart (`email`, `customer_id`,
`metadata` as given, `updated_at`), and the events `customer.customer.created` (with an
email), `cart.cart.updated`, `cart.updated`, in one transaction that locks the cart row.

## Left to Medusa

`region_id` (region change, re-pricing, custom-price deletion), addresses (address rows, tax
lines through the tax module), `sales_channel_id`, `promo_codes` (the promotion module),
`locale` (translations), `additional_data`, `null` values, `{}` metadata, a metadata that would
not change the row, an email a customer already has (linking an existing guest or registered
customer), a cart with a customer, and everything the refresh would write.

Open: the lock (as in [add-to-cart.md](add-to-cart.md)).
