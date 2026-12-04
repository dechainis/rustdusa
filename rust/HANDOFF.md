# Handoff

For a fresh session. Read [MAP.md](MAP.md) first; this says where the port stands today
(2026-12-04) and points to the rest. Skill to load: `rust-anything` (whole-app flow).

## Where it stands

- Endpoints answered by rustdusa: 19 of 497 (`tools/map.py`; table in [MAP.md](MAP.md)).
- Recorded cases: 181, replay 181/181 against the front door, fallback rate 16.6% (30/181)
  ([app-cases/replay-report.md](app-cases/replay-report.md)). The cases include the database
  rows and events each request leaves.
- Scenarios: `cart-basic` and `customer-account` pass (`tools/check.sh`).
- On a real store (private recordings, [ADR-002](DECISIONS.md)): 67/67 cases, 814/814 requests.
- The reader (`graph.rs`) follows links between modules; cart totals are exact decimals
  (`totals.rs`, 14 golden carts from Medusa).

## Next unit

`store/carts` is claimed and partial: `GET /store/carts/:id` is done. Next are its writes
(`POST /store/carts`, line items, update, shipping methods, taxes, promotions, complete), all
recorded and forwarded today (`writes-008` to `writes-014`). Before the first one, fill
[research/events.md](research/events.md): a write served by Rust must publish Medusa's events on
the Redis bus (BullMQ), and the recorded cases already hold the events each write publishes.
Then `store/shipping-options` and `store/payment-providers` (reads, forwarded today).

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
