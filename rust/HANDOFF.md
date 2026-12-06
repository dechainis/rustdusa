# Handoff

For a fresh session. Read [MAP.md](MAP.md) first; this says where the port stands today
(2026-12-06) and points to the rest. Skill to load: `rust-anything` (whole-app flow).

## Where it stands

- Endpoints with a route in rustdusa: 472 of 497 (`tools/map.py`; table in [MAP.md](MAP.md)).
  Each answers the cases it fully understands and forwards the rest. `any(...)` routes declare
  their methods with a `// ported:` comment for `map.py`. A route counts with any answer: many
  answer only their refusals (see `docs/routes.md`), so depth is measured by the fallback rate.
- Recorded cases: 2204, replay 2204/2204 against the front door, fallback rate 40.6% (894/2204).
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
- Six batches on 2026-12-04/06 (5, 5, 10, 10, 10 and 10 units), in worktrees with `RUSTDUSA_SLOT`
  and a shared limit on heavy steps, merged and re-recorded together.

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

Depth now: what each route still forwards (40.6% of the cases; by endpoint with the replay's
fallback names).

1. Authentication answered in Rust: Medusa's 401s (admin, authenticated store routes, `/auth`)
   and the auth provider routes' variants (register, login, reset).
2. A shared validator for the zod 400s of every write (one exists in `auth_mfa.rs`).
3. The store cart writes still forwarded (update, items, promotions, taxes, shipping methods,
   complete, payment collections and sessions).
4. The order change core: a general `order_preview` for every action, beginning claims and
   exchanges, their items; confirming returns, claims, exchanges and edits (new order versions,
   payment collections); fold `apply_new_version` (`admin/fulfillments.rs`) and the return guards
   into `order_changes.rs`.
5. Money on orders: cancel, credit lines, refunds, capture, authorize.
6. Draft orders: create, update, convert, items, promotions and shipping methods of their edits.
7. List filters, `q`, `order` and expanded `fields` on the admin and store lists.
8. The RBAC module installed (plan in [research/rbac.md](research/rbac.md)).
9. Configuration read by Rust itself (feature flags, modules, plugins): views and property labels
   ask Medusa's `GET /admin/feature-flags` today, which has to go before Node can be switched off.
   Views writes, translations, search indexes, index.
10. Files and background work: the local file provider, exports and imports, MFA with an
    encryption key, delayed webhook events; then the workflow engine (`run`, `subscribe`),
    `locking-postgres`, tax line and adjustment rows, the remaining subscribers.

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
- Views and property labels read the `view_configurations` flag from Medusa (cached 30 s): a
  dependency on Node to remove (Next unit 9).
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
