# Calculated prices and inventory quantity

Sources (under `node_modules/@medusajs/`):
- `pricing/dist/repositories/pricing.js`: the candidate prices query
- `pricing/dist/services/pricing-module.js`: `calculatePrices`, `isTaxInclusive`
- `medusa/dist/api/utils/middlewares/products/`: `set-pricing-context.js`,
  `normalize-data-for-context.js`, `set-tax-context.js`, `variant-inventory-quantity.js`
- `utils/dist/product/get-variant-availability.js`: `computeVariantAvailability`

Facts:
- Candidates: the price set's prices in the context's currency, not deleted, with
  `min_quantity <= 1` or none. A price list price applies when its list is active and its rules
  match; a price with rules applies when all match the context.
- With no price list: the calculated and the original price are the default price.
  `calculated_amount` is `parseFloat(amount)`; `raw_calculated_amount` is the stored `raw_amount`.
- Tax-inclusive: the region's preference when the price has a region rule, else the currency's
  preference, else false.
- Tax amounts are added only with `automatic_taxes` and a `country_code`.
- Inventory: for each inventory item of the variant, the sum of `stocked - reserved` at the
  locations of the sales channel, divided by `required_quantity`, floored; the minimum over the
  items; `null` with no item. Set only on variants with `manage_inventory`. The sales channel is
  the key's when it has exactly one; otherwise Medusa refuses.

Ported today: the plain case (one default price, no list, no rules, no tier) in
`rust/app/src/store/products.rs`; the others decline. Price lists, rules, tiers, customer groups
and tax amounts are open.
