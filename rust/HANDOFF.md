# Handoff

For a fresh session. Read [MAP.md](MAP.md) first; this says where the port stands today
(2026-12-04) and points to the rest. Skill to load: `rust-anything` (whole-app flow).

## Where it stands

- Endpoints answered by rustdusa: 41 of 497 (`tools/map.py`; table in [MAP.md](MAP.md)).
  `map.py` now counts `read_write(...)` routes and `any(...)` routes with a `// ported:` comment;
  before, three ported endpoints were missing from the count.
- Recorded cases: 447, replay 447/447 against the front door, fallback rate 33.1% (148/447)
  ([app-cases/replay-report.md](app-cases/replay-report.md)). The rate rises with each batch:
  most new cases are requests rustdusa must leave to Medusa. Each case's events now include their
  metadata (`source`, `object`, `action`, grouped or not); dates are normalized
  ([ADR-015](DECISIONS.md)).
- Ten scenarios (`tools/check.sh`), all with the same answers, rows and events (event metadata
  included): `auth`, `cart-address`, `cart-basic`, `cart-items`, `cart-merge`, `cart-payment`,
  `cart-shipping`, `cart-update`, `customer-account`, `customer-writes`.
- On a real store (private recordings, [ADR-002](DECISIONS.md)): 67/67 cases, 814/814 requests.
- Two batches of five units on 2026-12-04, each in its own worktree (`RUSTDUSA_SLOT`), merged and
  re-recorded together.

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

`store/carts` is partial (8 of 12). Next, in this order:

1. Tax rates in the fixture (open question 7 in [MAP.md](MAP.md)), then tax lines for items and
   shipping methods with rates; one tax module port shared by `cart_update.rs`, `cart_taxes.rs`
   and `cart_shipping.rs` (today `cart_shipping.rs` has its own minimal copy).
2. The payment collection refresh, so the cart routes stop declining a cart with a collection.
3. `POST /store/carts/:id/complete` with the system provider (authorize, the order module) and
   `GET /store/orders/:id`.
4. Promotions (`POST/DELETE /store/carts/:id/promotions`) and the promotion module.
5. The lock shared with Medusa, sessions (`/auth/session`), and the auth switch (question 6).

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
