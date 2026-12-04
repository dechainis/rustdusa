# Cart totals

How Medusa computes and writes a cart's totals. Ported in `rust/app/src/totals.rs` and
`rust/app/src/decimal.rs`, tested on 14 carts computed by Medusa's own function
(`reference/src/scripts/dump-totals-golden.js` → `rust/app/totals-golden.json`): taxes, tax-inclusive
prices, two rates, discounts with and without tax, thirds, a zero quantity, credit lines below
the currency's smallest unit, large and tiny amounts.

Sources (under `node_modules/@medusajs/`):
- `utils/dist/totals/cart/index.js`: `decorateCartTotals`
- `utils/dist/totals/line-item/index.js`, `shipping-method/index.js`, `tax/index.js`,
  `adjustment/index.js`, `credit-lines/index.js`
- `utils/dist/totals/math.js` (`MathBN`), `big-number.js`, `create-raw-properties-from-bignumber.js`
- `cart/dist/services/cart-module.js`: `shouldIncludeTotals`, `addRelationsToCalculateTotals`
- bignumber.js defaults: `DECIMAL_PLACES` 20, `ROUNDING_MODE` 4 (half up)

Facts:
- Arithmetic is exact decimal: add, subtract and multiply are exact; a division is rounded to 20
  decimal places, half away from zero. The order of operations matters: `(a / q) * q` is not
  always `a`.
- A total is written with `toNumber()`, and as 0 when within `MEDUSA_EPSILON` (0.0001) of zero.
  Its raw twin (`raw_total`) is `{ value: toPrecision(20) with trailing zeros trimmed,
  precision: 20 }`.
- The cart module computes totals only when the root fields name one of twenty total fields
  (or `*`). It then loads the items, shipping methods, their tax lines and adjustments, and the
  credit lines in full, whatever the fields say, and removes them from its own select; Medusa's
  query layer filters the fields afterwards. With no total field, no total exists anywhere.
- Per line item: `subtotal`, `total`, `original_subtotal`, `original_total`, `discount_subtotal`,
  `discount_tax_total`, `discount_total`, `tax_total`, `original_tax_total`, in that order; a
  shipping method has the same, with `discount_total` before `discount_subtotal`.
- A tax-inclusive price is divided by `1 + sum of rates / 100` to get the subtotal; each tax line
  then taxes the discounted subtotal at its own rate.
- Credit lines count only when their sum exceeds the currency's smallest unit (`1 / 10^digits`,
  0.01 when Medusa does not know the currency).
- An item or shipping method asked for with `*` shows `adjustments` and `tax_lines` (they were
  loaded), then its big number columns, then each total, then each total's raw twin, then what
  other modules add.

Traps:
- `isDefined(null)` is true: a `null` amount is not skipped, it throws. The columns are not null.
- serde_json must be built with `float_roundtrip`, or a decimal read back can be off by one bit.
- The totals Medusa writes on each tax line (`total`, `subtotal`) and adjustment are not ported:
  a `*` level over items or shipping methods that have any goes to Medusa.
