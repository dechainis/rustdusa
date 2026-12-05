# Taxes

How Medusa 2.23 picks the tax lines of a cart, and what it writes. Ported in
`rust/app/src/store/cart_taxes.rs` (and used by `cart_update.rs`) for the case where the lines
come out empty; the rest declines.

Sources (under `node_modules/@medusajs/`):
- `tax/dist/services/tax-module-service.js`: `getTaxLines`, `getTaxRateQueryForItem`,
  `rateMatchesQuery`, `getTaxRatesForItem`, `checkRuleMatches`, `prioritizeRates`,
  `normalizeTaxCalculationContext`, `normalizeRegionCodes`
- `tax/dist/providers/system.js` (`SystemTaxService`, identifier `system`)
- `core-flows/dist/tax/steps/get-item-tax-lines.js` (`normalizeTaxModuleContext`,
  `normalizeLineItemsForTax`, `normalizeLineItemsForShipping`)
- `core-flows/dist/cart/workflows/update-tax-lines.js`, `upsert-tax-lines.js`,
  `refresh-cart-items.js`, `refresh-payment-collection.js`
- `core-flows/dist/cart/steps/set-tax-lines-for-items.js`,
  `core-flows/dist/common/steps/get-translated-tax-lines.js`
- `cart/dist/services/cart-module.js` (`setLineItemTaxLines_`, `setShippingMethodTaxLines_`)
- `medusa/dist/api/store/carts/[id]/taxes/route.js`, `.../carts/validators.js`
  (`StoreCalculateCartTaxes` is `createSelectParams()`: `{ fields? }`, not strict)

## The model

- A **tax region** is a country (`country_code`, lower case) with a provider (`provider_id`,
  `tp_system` in a plain store), or a province of one (`province_code`, `parent_id`). At most one
  live region per country without a province, and one per country and province (unique indexes).
- A **tax rate** belongs to a region: `rate` (a Postgres `real`), `code`, `name`, `is_default`
  (at most one live default per region), `is_combinable`. A rate that is not the default applies
  through **rules** (`tax_rate_rule`): `reference` `product`, `product_type` or
  `shipping_option`, with a `reference_id`.
- The region of a store (`region.automatic_taxes`) says whether the cart's taxes are computed by
  themselves on every refresh. `POST /store/carts/:id/taxes` computes them anyway.

## When the tax module is asked

`getItemTaxLinesStep` builds the context (`normalizeTaxModuleContext`):
- without `automatic_taxes` and without `force_tax_calculation`: no context, **no line**;
- forced without a country on the shipping address: 400 `country code is required to calculate
  taxes` (the taxes route without an address);
- otherwise without a country: no line;
- the context carries the address (`province` as `province_code`, city, postal code, metadata),
  the customer and its groups, the shipping methods, `is_return`, the locale.

Gift cards are left out of the items (`!item.is_giftcard`), but the module is still called when
the cart has items at all. Items are sent as `{ id, product_id, product_type_id, quantity,
unit_price, currency_code }`, shipping methods as `{ id, shipping_option_id, unit_price }`.

## How the rates are chosen (`getTaxLines`)

1. The country and province are lowercased. The regions read are those of the country with no
   province and those of the country and that province.
2. With no region without a province: **no line at all** (a province region alone does nothing).
3. Candidate rates of those regions: the defaults, and the rates whose rules name one of the
   items' products, product types or shipping options. No ORDER BY: rows come in the order
   Postgres returns them.
4. Per item, the candidates whose region is one of those and that are the default or have a
   rule for this item (product or product type; shipping option for a shipping method).
5. `prioritizeRates` scores each candidate and sorts by the score (a stable sort, so ties keep
   the order of step 3):
   1. a rule on the product (or shipping option), in a province region;
   2. a rule on the product type, in a province region;
   3. the default of a province region;
   4. a rule on the product (or shipping option), in the country region;
   5. a rule on the product type, in the country region;
   6. the default of the country region;
   7. anything else.
   Quirk: `isProductTypeMatch` is true for any matching rule, a product rule included; the
   product checks come first, so it changes no score.
6. The item gets the first rate; when that rate `is_combinable` and its region has a parent, the
   parent region's best rate (the first in the sorted list whose region is the parent) is added.
   So an item gets zero, one or two rates.
7. The **provider of the country region** turns the rates into lines. The system provider writes
   one line per rate: `{ rate_id, rate: rate.rate || 0, name, code, line_item_id (or
   shipping_line_id), provider_id: "system" }`. Note `provider_id` is `"system"` (the provider's
   identifier), not the region's `tp_system`. A `null` rate becomes 0.

## What is written (`setTaxLinesForItemsStep`)

`setLineItemTaxLines(cart_id, lines)` and `setShippingMethodTaxLines(cart_id, lines)`, always both:
- every line gets a **new id** (`calitxl_`, `casmtxl_`) and is inserted (`upsert`) with
  `description` (the rate's name), `tax_rate_id`, `code`, `rate`, `provider_id`, `item_id` (or
  `shipping_method_id`), `data` (`null`); `metadata` `null`;
- every other live tax line of the cart's items (shipping methods) is **soft-deleted**
  (`deleted_at`, `updated_at`), even when the new line is the same rate.
- Events (the cart module's, from the ORM): `cart.line-item-tax-line.created` per new line,
  `cart.line-item-tax-line.deleted` per removed one (and the `shipping-method-tax-line` ones).
- With no line and no existing line, nothing is written and no event is published.

Seen in a lab run (a copy of the fixture with rates added by SQL; not in the recorded cases): a
default rate 19.6 for `de`, then `fr` with a default 20 and a product rule 7.5 on the item's
product: the `de` address writes one line at 19.6; `fr` writes a 7.5 line (the product rule
beats the default) and soft-deletes the 19.6 one; `POST .../taxes` again replaces the 7.5 line
with a new identical one; `it` (a region without rates) soft-deletes it. The `real` column holds
19.6 as `19.6` in the answers (Postgres prints a `real` with its shortest form).

## When the lines are recomputed

- `POST /store/carts/:id/taxes`: `updateTaxLinesWorkflow` with `force_tax_calculation` and
  `force_refresh_payment_collection`. It reads the cart (404 `Cart id not found: <id>`), refuses a
  completed one (`validateCartStep`), locks it, computes and sets the lines (translated to the
  cart's locale), then runs `refreshPaymentCollectionForCartWorkflow` with the cart id: with no
  payment collection that writes nothing; with one, its amount is set to the cart's total and its
  sessions deleted when the amount changed. The answer is the cart as `GET` would give it, with
  the query's `fields` (a `fields` in the body is accepted and ignored).
- `POST /store/carts/:id` with a shipping address that changes the country, province, postal
  code or city (`taxRelevantAddressChanged`), or a new region or locale: a forced
  `refreshCartItemsWorkflow`, which runs `updateTaxLinesWorkflow` (not forced: `automatic_taxes`
  decides). See [cart-update.md](cart-update.md).
- Adding a line item (`addToCartWorkflow`): `upsertTaxLinesWorkflow` for the new items only.

## Tax-inclusive prices

The tax lines only carry the rate. Whether a price includes tax is the line item's
`is_tax_inclusive` (from the price preference of the currency or region at pricing time); the
totals ([cart-totals.md](cart-totals.md)) divide a tax-inclusive price by `1 + sum of rates / 100`.

## Ported

The case where the module gives no line and the cart has none: the country of the address has
no live rate in any of its tax regions, and its region without a province, when there is one,
uses `tp_system`. That holds for the plain store's fixture (seven tax regions, no rate). Then:
- `POST /store/carts/:id/taxes` writes nothing: answered when anonymous, with no body or `{}`, a
  query of only `fields`, on an open cart with a live shipping address with a country (lower
  case), no locale, no payment collection and no live tax line on its items or shipping methods.
- A forced refresh on `POST /store/carts/:id` sets no line (see `cart_update.rs`).

## Left to Medusa

Any rate for the country (default or with rules, in a province region or not), another provider,
existing tax lines (they would be soft-deleted and replaced), a payment collection to refresh, a
locale, carts without a country (Medusa's 400), completed or unknown carts. To port the rates,
the fixture needs regions with rates (a default, a product rule, a province region with a
combinable rate) so that the recorded cases and scenarios can check them; the lab steps above
show what each writes.
