# Handoff

For a fresh session. Read [MAP.md](MAP.md) first; this says where the port stands today
(2026-12-04) and points to the rest. Skill to load: `rust-anything` (whole-app flow).

## Where it stands

- Endpoints with a route in rustdusa: 104 of 497 (`tools/map.py`; table in [MAP.md](MAP.md)).
  Each answers the cases it fully understands and forwards the rest.
- Recorded cases: 895, replay 895/895 against the front door, fallback rate 34.2% (306/895).
  Event lines in the cases write a JWT as its claims without `jti`, `iat` and `exp`
  (`tools/db.py`), so a password reset's random token no longer reorders them.
- Sixteen scenarios (`tools/check.sh`), all with the same answers, rows and events, including
  `checkout.json` end to end (cart, items, email, address, shipping, payment, completion, order),
  `cart-taxes`, `cart-promotions`, `auth-sessions`, `customer-cart`, `cart-payment-refresh`.
- The worker (`RUSTDUSA_WORKER=on`, off by default) is checked by `tools/worker-check.sh`.
- On a real store (private recordings, [ADR-002](DECISIONS.md)): 67/67 cases, 814/814 requests.
- The fixture now has an admin user, tax rates in Italy and five promotion codes; rows were
  appended, no earlier id changed.
- Three batches on 2026-12-04/05 (5, 5 and 10 units), each in worktrees with `RUSTDUSA_SLOT` and a
  shared limit on heavy steps, merged and re-recorded together.

## Recording order (read before adding inputs)

`tools/record.sh` replays every `rust/inputs/*.jsonl` in name order on one database reset, so a
file sees what the files before it wrote. The fixture's carts (`CART_EMPTY`, `CART_ITEMS`,
`CART_READY`) are shared, so the order decides which cases Rust can answer: the address cases
must run before the shipping methods (a method makes the cart decline addresses), the merge cases
before the addresses, the payment cases last (a collection makes most cart routes decline). Name
a new file to land where its cases expect the carts, or better, create its own cart. Medusa reads
a cart's items with no ORDER BY: once a cart has several items rewritten many times their order
is not stable between runs, so cases on those carts leave the item list out.

## Next unit

1. The order's own reads with totals (`decorateOrderTotals`, items formatted) so `GET
   /store/orders/:id` and the completion answer stop forwarding their default fields.
2. Admin writes, starting with products and inventory; admin orders (needs 1).
3. The generic reader: a parent loaded at the root written with its loaded collections (the ORM's
   identity map), then tax regions with provinces stop forwarding.
4. Several promotions at once, campaigns and rules; gift cards and credit lines.
5. The lock shared with Medusa (its locking module) for every cart write.
6. Workers: the two plain subscribers, then the workflow engine (ADR-019).

## In progress or broken

Nothing is half done. Known and decided for now:

- `GET /store/product-categories` with `fields` that replace the defaults and ask for both the
  parent and the children in full makes Medusa **write** (every category's `updated_at`).
  rustdusa forwards that request so the side effect stays Medusa's
  (`rust/app/src/store/categories.rs`, `checked`). Open question for the user in MAP.md.
- `rust-anything obligations` cannot list Medusa's routes (they live in a package):
  `tools/map.py` counts endpoints from `rust/app/medusa-routes.json` instead. Nothing is waived
  or attested; that is the user's call.

## How to check everything

```sh
tools/replay.sh                 # rust-anything app replay against the front door
tools/check.sh                  # scenarios: answers, rows, events
cargo test                      # field selection against Medusa's own results, and the rest
tools/map.py --write            # the unit table of MAP.md
rust-anything map . --write     # PORT_MAP.md
```

Local setup (containers, the fixture, the environment variables): the header of `tools/check.sh`
and `tools/db.py`. After changing the fixture: `tools/db.py load`, `tools/make_inputs.py`,
`tools/record.sh`.
