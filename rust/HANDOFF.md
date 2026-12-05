# Handoff

For a fresh session. Read [MAP.md](MAP.md) first; this says where the port stands today
(2026-12-04) and points to the rest. Skill to load: `rust-anything` (whole-app flow).

## Where it stands

- Endpoints answered by rustdusa: 29 of 497 (`tools/map.py`; table in [MAP.md](MAP.md)).
- Recorded cases: 344, replay 344/344 against the front door, fallback rate 27.3% (94/344)
  ([app-cases/replay-report.md](app-cases/replay-report.md)). Most new cases are requests
  rustdusa must leave to Medusa (errors, unsupported shapes), so the rate rises as cases are
  added. Dates are normalized ([ADR-015](DECISIONS.md)).
- Scenarios (`tools/check.sh`), all with the same answers, rows and events: `auth` (15 of 27
  steps in Rust), `cart-basic` (9 of 10), `cart-items` (10 of 14), `cart-update` (10 of 14),
  `customer-account` (12 of 20).
- On a real store (private recordings, [ADR-002](DECISIONS.md)): 67/67 cases, 814/814 requests.
- Batch of 2026-12-04: five units ported in parallel worktrees (`RUSTDUSA_SLOT`), merged and
  re-recorded together. Inputs of each unit live in `rust/inputs/zz-<unit>.jsonl`: recording
  replays all files in name order on one reset, so new files go last.

## Next unit

`store/carts` is still partial. Next, in this order:

1. Adding a variant already in the cart (the merge in `getLineItemActionsStep`).
2. Addresses on `POST /store/carts/:id` and tax lines (the tax module), then shipping methods
   (`POST /store/carts/:id/shipping-methods`).
3. Payment collections and sessions with the system provider, then `POST /store/carts/:id/complete`
   (the order module) and `GET /store/orders/:id`.
4. The lock shared with Medusa (its locking module), so a write in each server on one cart is
   serialized.
5. Sessions (`/auth/session`) and the rest of `store/customers` (create, update, addresses).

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
