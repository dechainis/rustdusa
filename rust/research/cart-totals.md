# Cart totals (to research before `GET /store/carts/:id`)

Open. The cart answer carries about forty computed totals (`item_total`, `subtotal`,
`tax_total`, `discount_total`, `shipping_total`... with `raw_*` twins). They are computed in
JavaScript from line items, adjustments, tax lines and shipping methods, with BigNumber
arithmetic.

To read before porting: `node_modules/@medusajs/utils/dist/totals/` (`cart`, `line-item`,
`shipping-method`, `tax`, `big-number`, `math`), and the cart route's fields and how it refreshes
a cart. Decimal arithmetic must be exact: no `f64`.
