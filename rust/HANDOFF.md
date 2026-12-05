# Handoff

For a fresh session. Read [MAP.md](MAP.md) first; this says where the port stands today
(2026-12-04) and points to the rest. Skill to load: `rust-anything` (whole-app flow).

## Where it stands

- Endpoints with a route in rustdusa: 197 of 497 (`tools/map.py`; table in [MAP.md](MAP.md)).
  Each answers the cases it fully understands and forwards the rest. `any(...)` routes declare
  their methods with a `// ported:` comment for `map.py`.
- Recorded cases: 1322, replay 1322/1322 against the front door, fallback rate 38.0% (502/1322).
  `tools/db.py` lists a case's rows by content with ids masked (rows made in one millisecond no
  longer change order between runs) and writes JWTs in events by their claims.
- Twenty-five scenarios (`tools/check.sh`), all with the same answers, rows and events.
- Workers: `tools/worker-check.sh`, `tools/subscribers-check.sh`; the shared lock:
  `tools/locking-check.sh`.
- On a real store (private recordings, [ADR-002](DECISIONS.md)): 67/67 cases, 814/814 requests.
- **Production requirement:** Medusa on `@medusajs/locking-redis` and `RUSTDUSA_LOCKING=redis`
  ([ADR-020](DECISIONS.md)); without it, concurrent writes on one cart, one served by each, lose
  updates.
- Four batches on 2026-12-04/05 (5, 5, 10 and 10 units), in worktrees with `RUSTDUSA_SLOT` and a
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

1. Order changes: returns accepted (needs order changes), claims, exchanges, order edits, draft
   orders (admin), fulfillments and their admin routes.
2. Admin writes left: product deletes, variants, options, categories; stock location updates and
   links; fulfillment sets; shipping options; reservations.
3. The generic reader: nested `fields` keep their `id` (`payment_sessions.data`), join keys in
   Medusa's order (`id` before `<alias>_id`), `payment_session_id` placement.
4. Tax lines and adjustments on orders (computed already; their serialized rows not compared).
5. The workflow engine's queues (ADR-019), `locking-postgres`, and the RBAC module (ADR-013).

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
