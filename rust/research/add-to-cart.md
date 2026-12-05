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

# Changing and removing a line item

`POST /store/carts/:id/line-items/:line_id` is `updateLineItemInCartWorkflow`;
`DELETE /store/carts/:id/line-items/:line_id` is `deleteLineItemsWorkflow`. Ported in
`rust/app/src/store/cart_items.rs` for the case below; the rest declines.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/store/carts/[id]/line-items/[line_id]/route.js`, `.../carts/validators.js`
  (`StoreUpdateCartLineItem`: `quantity >= 0`, optional `metadata`), `.../carts/middlewares.js`
- `core-flows/dist/cart/workflows/update-line-item-in-cart.js` (`findLineItemToUpdateStep`,
  `prepareLineItemUpdateStep`), `core-flows/dist/line-item/workflows/delete-line-items.js`,
  `core-flows/dist/line-item/steps/{delete-line-items,update-line-items,validate-line-items-in-cart}.js`
- `cart/dist/services/cart-module.js` (`updateLineItems`, `updateLineItemsWithSelector_`)

The update, in order:
1. Locks the cart and loads it with its items; an item id not among them is
   `404 Line item with id: <id> was not found`; a completed cart is refused (`validateCartStep`).
2. `quantity: 0` runs `deleteLineItemsWorkflow` inside the update (then `cart.updated` twice).
3. Otherwise it prices the item's variant again for the cart (pricing module, new quantity) and
   confirms inventory for the new quantity (the whole of it, not the difference).
4. `prepareLineItemUpdateStep`: the update is the body plus `unit_price` (the new calculated
   amount unless the item has a custom price), `is_tax_inclusive` (the calculated price's) and,
   when the body has none, `compare_at_unit_price` (the original amount for a sale price list,
   else `null`). Changing a quantity re-prices the item: a price changed since it was added is
   written too.
5. Updates the row (`updateLineItemsStepWithSelector`), refreshes the cart
   (`refreshCartItemsWorkflow` without items, so no tax line is upserted), publishes
   `cart.line-item.updated` (the module's) and `cart.updated`.

The delete locks the cart, checks the ids are live items of that cart (the same 404 otherwise),
soft-deletes them (`softDeleteLineItems`: `deleted_at` and `updated_at`, and the item's tax lines
and adjustments by cascade), refreshes the cart and publishes `cart.line-item.deleted` and
`cart.updated`. It does **not** run `validateCartStep`: Medusa deletes an item of a completed
cart. The answer is `{ id, object: "line-item", deleted: true, parent: <the cart as read> }`.

Seen in the recorded cases and the `cart-items` scenario: on a plain cart a change of quantity
writes the item's `quantity` and `updated_at` and nothing else; a delete writes `deleted_at` and
`updated_at` (Medusa sets them up to a millisecond apart, rustdusa to the same instant; both are
dates written during the run, which the checkers blank). The cart row is not touched.

Ported: on a cart that passes the same checks as an added item (open, no shipping address,
shipping method, payment collection, promotion or locale; no automatic promotion in the store),
for a live item of that cart with no tax lines or adjustments:
- update: a body of exactly `{ quantity }`, a whole number from 1 to a million other than the
  item's; no custom price and no compare-at price; the variant is live, its product published,
  and re-pricing gives back exactly the item's `unit_price`, `raw_unit_price` and
  `is_tax_inclusive` (one plain price); a managed variant has the stock for the new quantity.
- delete: no body.

Left to Medusa: quantity 0, `metadata` in the body, a re-pricing that changes the price, custom
or compare-at prices, items with tax lines or adjustments, a completed cart (where Medusa's
delete goes through), the same quantity (whether Medusa then writes `updated_at` was not
checked), unknown items (Medusa's 404).
