# The cart of a logged-in customer

What changes in the cart routes when the request carries a customer's token, and what
`POST /store/carts/:id/customer` does. Ported in `rust/app/src/store/cart_actor.rs`; checked by
`rust/inputs/zz-customer-carts.jsonl` and `scenarios/customer-cart.json`.

Sources (under `node_modules/@medusajs/`):
- `framework/dist/http/router.js` (the `/store` auth middleware), `framework/dist/http/middlewares/authenticate-middleware.js`
- `medusa/dist/api/store/carts/middlewares.js`, `route.js`, `[id]/route.js`, `[id]/customer/route.js`,
  `validators.js` (`StoreUpdateCartCustomer`), `helpers.js` (`refetchCart`)
- `core-flows/dist/cart/workflows/create-carts.js` (`prepareCartToCreateStep`),
  `steps/find-or-create-customer.js`, `workflows/transfer-cart-customer.js`,
  `workflows/refresh-cart-items.js`, `workflows/update-tax-lines.js`
- `utils/dist/core-flows/events.js` (`CUSTOMER_TRANSFERRED: "cart.customer_transferred"`)

## Who asks, on every cart route

Every `/store` route runs `authenticate("customer", ["bearer", "session"], { allowUnauthenticated:
true })`, after the publishable key and locale middlewares. A valid token sets `auth_context`; a
missing, invalid or expired one is no actor at all (no 401), and MFA is not required
(`requireMfa` defaults to `!allowUnauthenticated`). `POST /store/carts/:id/customer` adds its own
`authenticate("customer", ["session", "bearer"])`, strict: no actor is `401 {"message":"Unauthorized"}`.

Of the cart routes, only two read `req.auth_context` (grep of `medusa/dist/api/store/carts`):
`POST /store/carts` and `POST /store/carts/:id/customer`. `GET` and `POST /store/carts/:id`, the
line item routes, shipping methods, taxes and promotions pass nothing of the actor to their
workflow, and the workflows get no auth context: a customer's token changes nothing in what they
do. What does matter is the cart's own `customer_id` (pricing context with the customer's groups,
promotion rules), which is the cart's state, the same for an anonymous request; the ported
routes already decline what that could change (price lists and rules, promotions).

So the line item routes (add, change, remove), `POST /store/carts/:id` and the shipping methods
answer a valid customer token as they answer no token (`cart_actor::anonymous_or_customer`).
Still left to Medusa: a cookie (a session: express-session with `resave: true` writes the session
back to its store on each request), another scheme, and a token this port does not verify
(invalid, expired, of another actor type, MFA): Medusa treats those as no token, but that is its
own decision to keep.

## Creating a cart: `POST /store/carts` with a token

The route sends `customer_id: req.auth_context?.actor_id` to `createCartWorkflow`.
`findOrCreateCustomerStep({ customerId, email: input.email, hasAccount: false })` with a customer
id and no email retrieves the customer with its groups (`retrieveCustomer`: 404 when it is gone)
and creates nothing. `prepareCartToCreateStep` then sets `customer_id` to the customer's id and
`email` to `input.email ?? customer.email`. Nothing else changes: the same rows (the cart with
`customer_id` and `email`) and the same events as an anonymous cart (`cart.cart.created`, one
`cart.line-item.created` per item, `cart.created`); no customer event. A guest customer's token
works the same (the middleware never looks the actor up).

Ported: the anonymous create of `carts.rs` with a valid customer token for a live customer.
Left to Medusa: an email in the body with a token (`findOrCreateCustomerStep` then keeps a
registered customer, or looks for a guest by that email), a customer that is gone (Medusa's 404).

## Transferring a cart: `POST /store/carts/:id/customer`

Body: `StoreUpdateCartCustomer`, `z.object({}).strict()`, so `additional_data` is a 400 even
though the route reads `req.validatedBody.additional_data`. `transferCartCustomerWorkflow`:
1. reads the cart (`id, email, customer_id, customer.has_account, shipping_address.*, region.*,
   region.countries.*`, 404 when missing) and the customer (`id, email`, 404 when missing);
2. `shouldTransfer = cart.customer?.id !== customer.id`. The customer is read through the link,
   so a cart whose customer was deleted is transferred even to the same id. With the same
   customer nothing runs: no lock, no `validateCartStep` (a completed cart answers 200), no event;
   the route reads the cart back;
3. otherwise, under the cart's lock: `updateCartsStep([{ id, customer_id, email: customer.email
   }])`, **whoever owned the cart before**: Medusa does not check that the cart is anonymous or a
   guest's, a registered customer's cart is taken too (quirk kept);
4. `refreshCartItemsWorkflow({ cart_id, force_refresh: true })`: `validateCartStep` (a completed
   cart throws after the update, which is compensated: the row gets its old values back with a
   new `updated_at`, as in the cart update), every item priced again for the new customer and
   written only when it changes, `updateTaxLinesWorkflow` (nothing without a shipping country),
   `updateCartPromotionsWorkflow` with the cart's codes (REPLACE: adjustments, shipping methods),
   `refreshPaymentCollectionForCartWorkflow`;
5. `cart.customer_transferred` with `{ id, customer_id: customer.customer_id }`: the customer
   query has no `customer_id`, so it is `undefined` and only `{ id }` reaches the bus (quirk
   kept), with the module's `cart.cart.updated`.

Seen (scenario `customer-cart`, cart with one item, a guest customer and no address, no method):
one UPDATE of the cart (`customer_id`, `email`, `updated_at`), items untouched, events
`cart.cart.updated` and `cart.customer_transferred`. A cart with a shipping method is left to
Medusa and checked there as forwarded.

Ported: the same customer (step 2), and a transfer (3 to 5) on an open cart without a locale,
shipping method, payment collection, promotion, item adjustment or tax line, in a store with no
automatic promotion, whose region and sales channel are live (currency the region's), whose
current customer, if any, is live, with no shipping country or one with no tax rate, and whose
items the forced refresh gives back unchanged (`cart_update::items_unchanged`). The body is `{}`
as JSON, or no body without a content type (Medusa's body parser gives `{}`).

Left to Medusa: no or an unverified token (401), any other body, an unknown cart or customer
(404), a completed cart that must be transferred, and every cart whose refresh would write.

Open: the lock (as in [add-to-cart.md](add-to-cart.md)); the compensated write on a completed cart
is not recorded (it would touch a fixture cart other files read).
