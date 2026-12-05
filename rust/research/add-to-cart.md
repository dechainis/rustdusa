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
the store has no automatic promotion, the variant has exactly one plain price in the cart's
currency, and a managed variant has the stock. Everything else is Medusa's.

Open:
- The lock. Medusa locks the cart in its locking module (in memory by default, Redis when
  configured); rustdusa locks the cart row in Postgres, and with `RUSTDUSA_LOCKING=redis` also
  takes Medusa's Redis lock ([locking.md](locking.md)). With the in-memory default, two writes on
  the same cart at the same instant, one in each server, are not serialized against each other.
- Tax lines, promotions, shipping method refresh, payment collection refresh, quantity tiers,
  translations.

## Adding a variant already in the cart (the merge)

Sources (under `core-flows/dist/cart/`): `steps/get-line-item-pricing-quantities.js`,
`steps/get-line-item-actions.js`, `utils/find-matching-line-item.js`, `steps/update-line-items.js`,
`utils/prepare-confirm-inventory-input.js`.

1. `getLineItemPricingQuantitiesStep` lists the cart's live items of the variants being added
   (`lineItemFieldsForMerging`: `id, metadata, variant_id, quantity, unit_price,
   compare_at_unit_price, is_custom_price, is_tax_inclusive`) with no ORDER BY, and for each new
   item finds the match (`findMatchingLineItem`, below). With a match, the variant is priced for
   the summed quantity (the old one plus the added one), so a quantity tier can apply.
2. `prepareLineItemData` builds the new item as for a new line (`metadata` is the body's or `{}`,
   `is_custom_price` only when the body set `unit_price`, which the store route cannot).
3. `findMatchingLineItem(existing, new)` takes the **first** existing item where:
   - for a custom price: metadata matches and `unit_price` is equal;
   - otherwise (always, on the store route): metadata matches and the existing item has no
     custom price.
   "Metadata matches" is both absent (`isPresent`: `null`, or an object with no keys, so `null`
   and `{}` match each other) or `deepEqualObj` of both. A body with metadata matches only an item
   with equal metadata; a body without it matches only items with none.
4. `getLineItemActionsStep`: a match becomes an update `{ id, quantity: old + added, variant_id,
   unit_price: <new calculated price>, is_tax_inclusive: <new>, compare_at_unit_price: <new> ??
   <old> }`; no match creates a new item (also when the variant's items all have metadata).
5. `confirmVariantInventoryWorkflow` gets the updates too; `prepareConfirmInventoryInput` copies
   the update's quantity onto the input item of that variant, so the stock must cover the whole
   new quantity, not the added part.
6. `updateLineItemsStep` (cart module `updateLineItems` with ids) writes it, then
   `refreshCartItemsWorkflow` with the updated items and `cart.updated`.

Seen (the `cart-merge` scenario and the recorded `items`/`zz-zcart-merge` cases): on a plain
cart, a merge whose price does not change writes the item's `quantity` and `updated_at` only,
and publishes `cart.line-item.updated` (the module's) and `cart.updated`. The answer is the cart.

Ported: the body `{ variant_id, quantity }` on a cart that passes the add-to-cart checks; when no
live item of the variant matches, the new item as before; when exactly one matches, the merge,
if that item has no compare-at price, tax lines or adjustments, the summed quantity is at most a
million, pricing it for the summed quantity gives back its `unit_price`, `raw_unit_price` and
`is_tax_inclusive`, and a managed variant has the stock for the summed quantity (no backorder).
Left to Medusa: two or more matching items (Medusa's pick depends on row order), a price that
changed since the item was added (Medusa writes the new one), metadata in the body.

## Several items in one request

The store API has no batch route for line items in 2.23 (`POST /store/carts/:id/line-items`
takes one item, `StoreAddCartLineItem`); several items at once only come with a new cart.

## Creating a cart with items

`POST /store/carts` with `items` (`CreateCart`: each `{ variant_id, quantity > 0, metadata? }`)
runs the same `createCartWorkflow` (`core-flows/dist/cart/workflows/create-carts.js`):
`getVariantsAndItemsWithPrices` prices each item for its own quantity,
`confirmVariantInventoryWorkflow` checks each item's quantity on its own, `prepareCartToCreateStep`
and `createCartsStep` insert the cart and, in the cart module's `createCarts_`, its items in one
bulk insert in the body's order; then `updateTaxLinesWorkflow` (nothing without a shipping
address), `updateCartPromotionsWorkflow` (nothing without codes or automatic promotions),
`refreshPaymentCollectionForCartWorkflow` (nothing without a collection) and `cart.created`.
Items are **not** merged: one variant twice makes two line items, each checked for its own
quantity only.

Seen: one `cart` row, one `cart_line_item` row per item (as an added line, `metadata` `{}`), and
the events `cart.cart.created`, one `cart.line-item.created` per item, and `cart.created`.

Ported: the create of `carts.rs` (anonymous, one sales channel on the key, a region with more
than one country) with `items` of one to twenty `{ variant_id, quantity }`, each of a different
variant, each a variant of a published product with one plain price and, when managed, the stock
for its quantity; and no automatic promotion in the store. Left to Medusa: an empty list,
one variant twice, item metadata, anything else in the body.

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
