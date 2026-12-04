# Handoff

For a fresh session. Read [MAP.md](MAP.md) first; this says where the port stands today
(2026-12-04) and points to the rest. Skill to load: `rust-anything` (whole-app flow).

## Where it stands

- Endpoints answered by rustdusa: 18 of 497 (`tools/map.py`; table in [MAP.md](MAP.md)).
- Recorded cases: 132, replay 132/132 against the front door, fallback rate 27.3% (36/132)
  ([app-cases/replay-report.md](app-cases/replay-report.md)). The cases include the database
  rows and events each request leaves.
- Read list on running servers: 101/101 identical, 91 answered in Rust
  (`tools/compare_reads.py scenarios/reads-store.txt`).
- Scenarios: `cart-basic` and `customer-account` pass (`tools/check.sh`).
- On a real store (private recordings, [ADR-002](DECISIONS.md)): 67/67 cases, 814/814 requests.

## Next unit

`store/carts`, starting with `GET /store/carts/:id` (four recorded cases, all forwarded today:
`writes-001` to `writes-004`). Read [research/cart-totals.md](research/cart-totals.md) and fill it
before porting: the totals need exact decimal arithmetic. Then the cart writes, which need
[research/events.md](research/events.md): a write served by Rust must publish Medusa's events.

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
