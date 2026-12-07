# Handoff

For a fresh session. Read [MAP.md](MAP.md) first; this says where the port stands today
(2026-12-07) and points to the rest. Skill to load: `rust-anything` (whole-app flow).

## Where it stands

- Endpoints with a route in rustdusa: 494 of 497 (`tools/map.py`; table in [MAP.md](MAP.md)).
  Each answers the cases it fully understands and forwards the rest. `any(...)` routes declare
  their methods with a `// ported:` comment for `map.py`. A route counts with any answer: many
  answer only their refusals (see `docs/routes.md`), so depth is measured by the fallback rate.
- Recorded cases: 2997, replay 2997/2997 against the front door, fallback rate 9.8% (294/2997).
  The fallback rate counts recorded cases only: many successful writes (confirming claims,
  exchanges and edits, imports, creating drafts and products) have refusal cases but no success
  case yet, so they are still Medusa's whatever the rate says.
  `tools/db.py` lists a case's rows by content, new ids masked and the baseline's ids kept in the
  sort key (rows made in one millisecond keep one order between runs), and writes JWTs in events by
  their claims.
- Fifty-six scenarios (`tools/check.sh`), all with the same answers, rows and events. A scenario
  can start both Medusas with feature flags (`"medusa_env"`, `MEDUSA_FF_*` only).
- Workers: `tools/worker-check.sh` (passes the scenario's `medusa_env` and `opaque_patterns`), `tools/subscribers-check.sh`; the shared lock:
  `tools/locking-check.sh`.
- On a real store (private recordings, [ADR-002](DECISIONS.md)): 67/67 cases, 814/814 requests.
- **Production requirement:** Medusa on `@medusajs/locking-redis` and `RUSTDUSA_LOCKING=redis`
  ([ADR-020](DECISIONS.md)); without it, concurrent writes on one cart, one served by each, lose
  updates. No deployment switches before the whole port is validated without Node
  ([ADR-014](DECISIONS.md)); Rust does all of it ([ADR-023](DECISIONS.md)).
- Eight batches on 2026-12-04/07 (5, 5, 10, 10, 10, 10, 10 and 10 units), in worktrees with
  `RUSTDUSA_SLOT` and a shared limit on heavy steps, merged and re-recorded together.
- Before every route: `auth_answers::gate` answers Medusa's `authenticate` 401s, and
  `validation::layer` the zod 400s (one validator: 175 schemas generated from Medusa's validators
  by `tools/zod_schemas.js`, used by the layer and by the routes). Medusa's configuration is read from `rust/app/medusa-config.json`
  (`reference/src/scripts/dump-config.ts`); feature flags are resolved in Rust.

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

Depth now: what each route still forwards (9.8% of the cases; by endpoint with the replay's
fallback names), and the successful writes no case covers yet.

1. Confirming claims (new order version, payment collection or refund) and their outbound items.
2. Confirming exchanges, receiving returns (receive, confirm, dismiss).
3. Confirming order edits; the order preview with transactions; adjustment and tax line rows in
   change previews.
4. Product imports (`/admin/products/import` and its confirm).
5. Successful catalog writes: creating products with options, variants and prices; variants.
6. Store carts and orders: creating carts, line items, promotions, transfers.
7. Successful inventory, stock location, shipping option and fulfillment writes.
8. Draft orders: creating them, their edits (items, promotions, shipping methods) and confirm.
9. Admin lists still forwarded (customers, orders, payments, users, workflow executions), views
   entities and columns with the flag on, `storeRelationsLimit`, `GET /admin/modules`.
10. The final check without Node: every case and scenario answered with Medusa stopped; the Rust
    worker writing `EVENT_LOG.raw`; `scenario_diff.py` with non-ASCII paths.

## In progress or broken

Nothing is half done. Known and decided for now:

- Inputs Medusa answers differently from run to run are not recorded as they are: parallel
  workflow branches that race (a variant without a price set against a missing price list) and
  ids made in one millisecond answered by id (two translations in one batch). The inputs are
  written so that one answer is possible (`tools/make_inputs.py` says why at each).
- `GET /admin/modules`: Medusa lists the modules in an order that changes between starts; no
  route yet.
- Many routes answer only their refusals in Rust (returns, claims, exchanges and draft order
  edits past their simple cases, order cancel, credit lines, refunds, uploads, imports; see
  `docs/routes.md`): `map.py` counts a route with any answer, so its numbers say where Rust has a
  route, not how much of it.
- The auth routes assume Medusa's default auth module (emailpass alone): a store with other
  providers runs with `RUSTDUSA_AUTH=off`.
- `tools/make_inputs.py`: the admin token of a later section names an auth identity that does
  not exist (`authid_01ADMINFIXTURE…`), so one auth-users case gets Medusa's 404 and is
  forwarded. Harmless, to tidy.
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
