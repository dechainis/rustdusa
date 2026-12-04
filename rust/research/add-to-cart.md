# Adding a line item

What `POST /store/carts/:id/line-items` does: Medusa's `addToCartWorkflow`. Ported in
`rust/app/src/store/cart_items.rs` for the case below; the rest declines.

Sources (under `node_modules/@medusajs/core-flows/dist/cart/`):
- `workflows/add-to-cart.js`, `workflows/get-variants-and-items-with-prices.js`,
  `workflows/refresh-cart-items.js`, `workflows/confirm-variant-inventory.js`
- `utils/prepare-line-item-data.js`, `utils/prepare-confirm-inventory-input.js`, `utils/fields.js`
- `steps/get-line-item-actions.js`, `steps/validate-cart.js`, `steps/validate-line-item-prices.js`

What the workflow does, in order:
1. Takes a lock on the cart id (Medusa's locking module), loads the cart, refuses a completed one.
2. Prices the variants for the cart's region, currency and customer (the pricing module, with
   quantity tiers), and refuses a variant that does not exist, whose product is not published,
   or that has no price.
3. Builds each line item from the variant and its product (`prepareLineItemData`): `title` is the
   product's, `subtitle` the variant's title, `thumbnail` the variant's or the product's,
   `product_type` and `product_collection` their names, `is_discountable` the product's
   `discountable`, `requires_shipping` true when the product has a shipping profile or one of the
   variant's inventory items requires shipping, `unit_price` the calculated amount,
   `is_tax_inclusive` the calculated price's, `metadata` `{}`.
4. Decides per item: a line item of the cart with the same variant (and matching price and
   metadata) gets its quantity increased; otherwise a new one is created.
5. Confirms inventory for managed variants: for each inventory item, the stock available
   (stocked minus reserved) at the stock locations of the cart's sales channel must cover the
   quantity times the required quantity, unless backorder is allowed.
6. Creates and updates the line items.
7. Refreshes the cart (`refreshCartItemsWorkflow`, not forced): tax lines for the new items,
   the cart's promotions and their adjustments, shipping methods, the payment collection.
   Existing items are not re-priced.
8. Publishes `cart.line-item.created` (the module's) and `cart.updated`, releases the lock.

Seen in the recorded case: a new item on a cart with no address, promotion, shipping method or
payment collection writes exactly one `cart_line_item` row and those two events; the cart row
itself is not touched.

Ported: that case. A request is answered in Rust only when the cart is open, has no shipping
address (so no tax lines), no shipping method, no payment collection, no promotion, no locale,
no line item of the same variant, the store has no automatic promotion, the variant has exactly
one plain price in the cart's currency, and a managed variant has the stock. Everything else is
Medusa's.

Open:
- The lock. Medusa locks the cart in its locking module (in memory by default, Redis when
  configured); rustdusa locks the cart row in Postgres. Two writes on the same cart at the same
  instant, one in each, are not serialized against each other.
- Tax lines, promotions, shipping method refresh, payment collection refresh, quantity tiers,
  merging into an existing line item, translations.
