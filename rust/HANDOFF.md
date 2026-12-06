# Handoff

For a fresh session. Read [MAP.md](MAP.md) first; this says where the port stands today
(2026-12-06) and points to the rest. Skill to load: `rust-anything` (whole-app flow).

## Where it stands

- Endpoints with a route in rustdusa: 482 of 497 (`tools/map.py`; table in [MAP.md](MAP.md)).
  Each answers the cases it fully understands and forwards the rest. `any(...)` routes declare
  their methods with a `// ported:` comment for `map.py`. A route counts with any answer: many
  answer only their refusals (see `docs/routes.md`), so depth is measured by the fallback rate.
- Recorded cases: 2634, replay 2634/2634 against the front door, fallback rate 21.0% (554/2634).
  `tools/db.py` lists a case's rows by content, new ids masked and the baseline's ids kept in the
  sort key (rows made in one millisecond keep one order between runs), and writes JWTs in events by
  their claims.
- Forty-four scenarios (`tools/check.sh`), all with the same answers, rows and events. A scenario
  can start both Medusas with feature flags (`"medusa_env"`, `MEDUSA_FF_*` only).
- Workers: `tools/worker-check.sh`, `tools/subscribers-check.sh`; the shared lock:
  `tools/locking-check.sh`.
- On a real store (private recordings, [ADR-002](DECISIONS.md)): 67/67 cases, 814/814 requests.
- **Production requirement:** Medusa on `@medusajs/locking-redis` and `RUSTDUSA_LOCKING=redis`
  ([ADR-020](DECISIONS.md)); without it, concurrent writes on one cart, one served by each, lose
  updates. No deployment switches before the whole port is validated without Node
  ([ADR-014](DECISIONS.md)); Rust does all of it ([ADR-023](DECISIONS.md)).
- Seven batches on 2026-12-04/06 (5, 5, 10, 10, 10, 10 and 10 units), in worktrees with
  `RUSTDUSA_SLOT` and a shared limit on heavy steps, merged and re-recorded together.
- Before every route: `auth_answers::gate` answers Medusa's `authenticate` 401s, and
  `validation::layer` the zod 400s of 58 admin writes (schemas generated from Medusa's validators
  by `tools/zod_schemas.js`). Medusa's configuration is read from `rust/app/medusa-config.json`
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

Depth now: what each route still forwards (21.0% of the cases; by endpoint with the replay's
fallback names).

1. Confirming order changes: returns, claims, exchanges and edits (new order versions, payment
   collections), and claim and exchange outbound items.
2. The workflow engine routes (`run`, `subscribe`) and the remaining subscribers.
3. Exports and imports of products, orders and inventory; customer exports with orders.
4. MFA with an encryption key (AES-GCM TOTP secrets, recovery codes).
5. `locking-postgres`; tax line and adjustment rows on orders.
6. Views (entities, columns, `active`), translations in batch, `/admin/search`, `GET /admin/modules`.
7. The validators still duplicated in route modules folded into `validation.rs`.
8. The category read that writes (below), reproduced in Rust.
9. The duplicate events seen under load in a scenario's Medusa (a BullMQ job processed twice?).
10. The final check without Node: every case and scenario answered with Medusa stopped.

## In progress or broken

Nothing is half done. Known and decided for now:

- `GET /store/product-categories` with `fields` that replace the defaults and ask for both the
  parent and the children in full makes Medusa **write** (every category's `updated_at`).
  rustdusa forwards that request so the side effect stays Medusa's
  (`rust/app/src/store/categories.rs`, `checked`) until Rust reproduces the write (decided,
  [ADR-023](DECISIONS.md)).
- Many routes answer only their refusals in Rust (returns, claims, exchanges and draft order
  edits past their simple cases, order cancel, credit lines, refunds, MFA, uploads, exports; see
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
