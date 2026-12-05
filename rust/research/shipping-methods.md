# Choosing a shipping method

What `POST /store/carts/:id/shipping-methods` does: Medusa's `addShippingMethodToCartWorkflow`.
Ported in `rust/app/src/store/cart_shipping.rs` for the case below; the rest declines.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/store/carts/[id]/shipping-methods/route.js`, `.../carts/validators.js`
  (`StoreAddCartShippingMethods`), `.../carts/middlewares.js`
- `core-flows/dist/cart/workflows/add-shipping-method-to-cart.js`,
  `workflows/list-shipping-options-for-cart-with-pricing.js`, `workflows/refresh-cart-items.js`,
  `workflows/upsert-tax-lines.js`, `workflows/update-cart-promotions.js`,
  `workflows/refresh-cart-shipping-methods.js`
- `core-flows/dist/cart/steps/validate-cart-shipping-options.js`,
  `validate-shipping-options-price.js`, `validate-shipping-methods-data.js`,
  `add-shipping-method-to-cart.js`, `remove-shipping-method-from-cart.js`,
  `upsert-tax-lines-for-items.js`; `core-flows/dist/tax/steps/get-item-tax-lines.js`
- `cart/dist/services/cart-module.js` (`addShippingMethods`), `fulfillment/dist/services/
  fulfillment-provider.js`, `fulfillment-manual/dist/services/manual-fulfillment.js`
- `tax/dist/services/tax-module-service.js` (`getTaxLines`, `getTaxRatesForItem`,
  `prioritizeRates`), `tax/dist/providers/system.js`
- `utils/dist/modules-sdk/medusa-service.js` (`interceptEntityMutationEvents`: event names)

## The route

- Body (zod, not strict: unknown keys are dropped): `{ option_id, data? }` or an array of those.
  The route turns it into `options: [{ id, data }]`. Query: `fields`, as a cart read.
- Runs the workflow, then answers the cart as `GET /store/carts/:id` would (`refetchCart`).

## The workflow, in order

1. Locks the cart (2 s timeout, 10 s ttl), reads it with `cartFieldsForRefreshSteps`
   (404 when missing), `validateCartStep` (400 `Cart <id> is already completed.`).
2. `listShippingOptionsForCartWithPricingWorkflow` for the given ids, `is_return: false`: the
   same zones, rules and prices as `GET /store/shipping-options` (see
   [shipping-options.md](shipping-options.md)); flat options are priced with the whole cart as
   the pricing context (the GET passes only the pricing keys: both hold `region_id` and
   `currency_code`, which is all a price rule the port accepts can name).
3. `validateCartShippingOptionsStep`: an id not listed is `400 Shipping Options are invalid for
   cart.`; `validateCartShippingOptionsPriceStep`: an option without a calculated amount is a 400.
4. `validateAndReturnShippingMethodsDataStep`: the option's provider validates
   `(option.data ?? {}, input.data ?? {}, context)`. The manual provider returns the method data
   as it came, so the method's `data` is `{}` without `data` in the body.
5. In parallel: `removeShippingMethodFromCartStep` soft-deletes the cart's methods whose option
   has no shipping profile or one of the incoming options' profiles (a method whose option is
   gone is removed too); `addShippingMethodToCartStep` creates `{ shipping_option_id, amount:
   calculated_amount, is_tax_inclusive: !!is_calculated_price_tax_inclusive, data, name:
   option.name, cart_id }`.
6. `refreshCartItemsWorkflow` with `shipping_methods: <created>` (not forced):
   - `upsertTaxLinesWorkflow` for the new methods only (no items): `getItemTaxLinesStep` gives
     nothing when the region has no `automatic_taxes` or the address no `country_code`; else
     the tax module's `getTaxLines`: tax regions of the country (no province, or the address's
     province), none without the country-level one; candidate rates are the regions' default
     rates and those with a `shipping_option` rule for the option; the best by priority (province
     before country, rule before default), plus the parent's when combinable. The system
     provider turns each rate into `{ rate_id, rate: rate || 0, name, code, provider_id:
     "system" }`, stored as `cart_shipping_method_tax_line` (`description` = name, `tax_rate_id`,
     `code`, `rate`, `provider_id`, `shipping_method_id`; `metadata` and `data` null);
   - `updateCartPromotionsWorkflow` (REPLACE with the cart's codes): adjustments, then
     `refreshCartShippingMethodsWorkflow`, which lists and prices the cart's methods again and
     updates them (same values: no UPDATE);
   - `refreshPaymentCollectionForCartWorkflow`.
7. `cart.updated`, lock released.

## Seen on a plain Medusa

In the recorded cases (`rust/inputs/zz-store-shipping-methods.jsonl`, named to record after
every other file), the scenario `cart-shipping`, and that scenario run again from a copy of the
fixture with one default 19% rate for `de` (`tools/check.sh` with `RUSTDUSA_TEMPLATE`; both
servers agreed, Rust writing the tax line):

- A method writes one `cart_shipping_method` row: `name`, `amount`, `raw_amount` (`{"value":
  "10", "precision": 20}`), `is_tax_inclusive`, `shipping_option_id`, `data` `{}`, the dates;
  `description` and `metadata` null. The cart row is not touched.
- A replaced method gets `deleted_at` and `updated_at` (equal). **Its tax lines are not
  soft-deleted**: they stay live on the deleted method (Medusa's quirk, kept).
- With a rate, one `cart_shipping_method_tax_line` per new method, `provider_id` `system`.
- Events: `cart.shipping-method.created`, `cart.shipping-method.deleted` (per removed method),
  `cart.shipping-method-tax-line.created` (with a rate), `cart.updated`. The module events'
  metadata has `object: "shipping_method"` / `"shipping_method_tax_line"` (the class name in
  snake case; the event name is its kebab case).
- No tax rate for the country (the fixture): no tax line, whatever the address.

## Ported

An anonymous JSON request, body exactly `{ option_id }`, query only `fields` (no raw totals),
on a cart that is open, has no locale, a live region, no payment collection, no promotion, no
item adjustment, in a store without automatic promotions; the option is listed for the cart by
the code of `GET /store/shipping-options` with a flat price, is of the `manual_manual` provider,
and its amount is a decimal a JavaScript number holds exactly. The cart has at most one live
shipping method, replaced by the new one (its option live, with no profile or the same one) and
without adjustments. Taxes: none (no `automatic_taxes`, no country), or the country has no tax
region, or one live region (no province, no parent, `tp_system`) with no rate or exactly one
rate, live, default and without rules.

Then, in one transaction that locks the cart row: the new method, the old one soft-deleted, the
tax line for the one rate; then the events above; then the cart as a read gives it.

## Left to Medusa

An array of options, `data`, `additional_data`, unknown keys, every error (unknown cart or
option, completed cart, no price), calculated options, other fulfillment providers, translations
(a locale), several methods on the cart or one of another profile kept beside the new one,
methods with adjustments, promotions, payment collections, and any other tax setup (province
regions, several rates, rules, combinable rates, another tax provider, soft-deleted rows).

Overlap: the tax lookup in `cart_shipping.rs::tax_rate` is a minimal copy of the tax module for
one shipping method. The port of addresses and item tax lines (`cart_update.rs`, done in
parallel) needs the same lookup for items; the two should become one module when merged.

Open: the lock (as in [add-to-cart.md](add-to-cart.md)); the staging order of
`cart.shipping-method.created` and `.deleted`, which Medusa emits from two parallel steps
(always created first in every run seen; rustdusa publishes them in that order).
