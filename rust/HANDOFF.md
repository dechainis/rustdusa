# Handoff

For a fresh session. Read [MAP.md](MAP.md) first; this says where the port stands today
(2026-12-04) and points to the rest. Skill to load: `rust-anything` (whole-app flow).

## Where it stands

- Endpoints answered by rustdusa: 21 of 497 (`tools/map.py`; table in [MAP.md](MAP.md)).
- Recorded cases: 193, replay 193/193 against the front door, fallback rate 20.2% (39/193)
  ([app-cases/replay-report.md](app-cases/replay-report.md)). The rate went up because the new
  cases are mostly requests rustdusa must leave to Medusa (errors, merges). The cases include
  the database rows and events each request leaves; dates are normalized
  ([ADR-015](DECISIONS.md)).
- Scenarios: `cart-basic` (6 of 10 steps answered in Rust) and `customer-account` pass
  (`tools/check.sh`).
- On a real store (private recordings, [ADR-002](DECISIONS.md)): 67/67 cases, 814/814 requests.
- Writes served in Rust: `POST /store/carts` and `POST /store/carts/:id/line-items`, each for
  its plain case, with their events published on Medusa's bus.

## Next unit

`store/carts` is claimed and partial. Next, in this order:

1. `POST /store/carts/:id/line-items/:line_id` (quantity) and `DELETE` of a line item
   (`updateLineItemInCartWorkflow`, `deleteLineItemsWorkflow`): recorded as `writes-011` and
   `writes-013`. Read both workflows and add to [research/add-to-cart.md](research/add-to-cart.md).
2. Adding a variant already in the cart (the merge in `getLineItemActionsStep`).
3. `POST /store/carts/:id` (email, addresses): it creates a guest customer and addresses, then
   tax lines once there is a country: needs the tax module.
4. The lock: Medusa's locking module, so a write in each server on one cart is serialized.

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
