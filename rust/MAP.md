# Map

The plan and the claims of the port; it points to the other files and copies nothing from them.
A session starts here, then reads [HANDOFF.md](HANDOFF.md). The measured state is in
`PORT_MAP.md` (`rust-anything map --write`) and in the unit table below (`tools/map.py --write`).

## Goal

All of Medusa 2.23.1's own backend in Rust: the Store API, the Admin API, auth, workflows, the
event bus, subscribers and scheduled jobs, until Node no longer runs. The admin dashboard is a
frontend and stays as it is. A store's own code is out of scope ([ADR-002](DECISIONS.md)).

## Decisions

[DECISIONS.md](DECISIONS.md): ADR-001 front door · ADR-002 Medusa only · ADR-003 plain Medusa as
the original · ADR-004 equivalence bar · ADR-005 same database and wire · ADR-006 stack ·
ADR-007 answer only what is understood · ADR-008 generic reader · ADR-009 scenarios and recorded
cases · ADR-010 events on Medusa's bus · ADR-011 layout · ADR-012 checkpoints (proposed) ·
ADR-013 scope of the Admin API (proposed) · ADR-014 cutover (proposed) · ADR-015 recorded cases normalize dates.

Terms: [GLOSSARY.md](GLOSSARY.md). Rules every unit keeps: [RULES.md](RULES.md)
(`rust-anything rules .`). What each ported route does: [../docs/routes.md](../docs/routes.md).
How the numbers are measured: [../docs/baseline.md](../docs/baseline.md).

## How a unit is done

1. Claim it in the table (`claimed by <session> <date>`).
2. Read the research it depends on ([research/](research/)) and Medusa's source for its routes.
3. Record: single requests into `rust/app-cases/http/` with `tools/record.sh`; chained flows as a
   scenario in `scenarios/`.
4. Port in `rust/app`, with the generic reader where it reads.
5. Check: `tools/replay.sh` (rust-anything `app replay` against the front door) and
   `tools/check.sh` (scenarios: answers, rows, events), both at 100%, and
   `tools/compare_reads.py` on the read list.
6. Document the route in `docs/routes.md`, run `tools/map.py --write` and
   `rust-anything map . --write`, mark it done with its results, write `HANDOFF.md`.

## Order

Foundations first, then by what a storefront uses, then the admin:

1. `store/carts` read with totals, then cart writes with their events ([research/cart-totals.md](research/cart-totals.md), [research/events.md](research/events.md))
2. `store/shipping-options`, `store/payment-providers`, `store/payment-collections`, cart completion, `store/orders`
3. `auth` (login, register, sessions, tokens), `store/customers` writes
4. `store/products/:id`, `store/product-variants`, `store/return-reasons`, `store/returns`, `store/locales`
5. Workers: the event bus consumer, the workflow engine, Medusa's subscribers and jobs
6. `admin/*`, by resource: products, orders, customers, inventory, pricing, promotions, regions,
   shipping, settings; order edits, returns, claims and exchanges last
7. Node off

## Units

<!-- units:begin -->
41 of 497 endpoints answered by rustdusa (8.2%).

| Unit | State | Endpoints | Claimed by | Notes |
| --- | --- | --- | --- | --- |
| `store/carts` | partial | 8/12 | session 2026-12-04 | done on a plain cart: read, create (empty or with items), update (email, metadata, addresses), add/merge/change/remove line items, shipping methods, taxes without a rate. Next: tax rates (needs them in the fixture), promotions, complete |
| `store/collections` | done | 2/2 |  |  |
| `store/currencies` | done | 2/2 |  |  |
| `store/customers` | partial | 7/8 |  |  |
| `store/locales` | open | 0/1 |  |  |
| `store/orders` | partial | 1/6 |  |  |
| `store/payment-collections` | partial | 2/3 |  |  |
| `store/payment-providers` | done | 1/1 |  |  |
| `store/product-categories` | done | 2/2 |  |  |
| `store/product-options` | done | 2/2 |  |  |
| `store/product-tags` | done | 2/2 |  |  |
| `store/product-types` | done | 2/2 |  |  |
| `store/product-variants` | done | 2/2 |  |  |
| `store/products` | done | 2/2 |  |  |
| `store/regions` | done | 2/2 |  |  |
| `store/return-reasons` | done | 2/2 |  |  |
| `store/returns` | open | 0/1 |  |  |
| `store/search` | open | 0/1 |  |  |
| `store/shipping-options` | partial | 1/2 |  |  |
| `auth` | partial | 1/20 |  |  |
| `hooks` | open | 0/1 |  |  |
| `cloud` | open | 0/2 |  |  |
| `rbac` | open | 0/24 |  |  |
| `admin/api-keys` | open | 0/7 |  |  |
| `admin/audit-logs` | open | 0/2 |  |  |
| `admin/campaigns` | open | 0/6 |  |  |
| `admin/claims` | open | 0/21 |  |  |
| `admin/collections` | open | 0/6 |  |  |
| `admin/currencies` | open | 0/2 |  |  |
| `admin/customer-groups` | open | 0/6 |  |  |
| `admin/customers` | open | 0/12 |  |  |
| `admin/draft-orders` | open | 0/21 |  |  |
| `admin/exchanges` | open | 0/18 |  |  |
| `admin/feature-flags` | open | 0/1 |  |  |
| `admin/fulfillment-providers` | open | 0/2 |  |  |
| `admin/fulfillment-sets` | open | 0/5 |  |  |
| `admin/fulfillments` | open | 0/3 |  |  |
| `admin/index` | open | 0/2 |  |  |
| `admin/inventory-items` | open | 0/12 |  |  |
| `admin/invites` | open | 0/6 |  |  |
| `admin/layouts` | open | 0/4 |  |  |
| `admin/locales` | open | 0/2 |  |  |
| `admin/modules` | open | 0/1 |  |  |
| `admin/notifications` | open | 0/2 |  |  |
| `admin/order-changes` | open | 0/1 |  |  |
| `admin/order-edits` | open | 0/11 |  |  |
| `admin/orders` | open | 0/20 |  |  |
| `admin/payment-collections` | open | 0/4 |  |  |
| `admin/payments` | open | 0/5 |  |  |
| `admin/plugins` | open | 0/1 |  |  |
| `admin/price-lists` | open | 0/8 |  |  |
| `admin/price-preferences` | open | 0/5 |  |  |
| `admin/product-categories` | open | 0/6 |  |  |
| `admin/product-options` | open | 0/9 |  |  |
| `admin/product-tags` | open | 0/5 |  |  |
| `admin/product-types` | open | 0/5 |  |  |
| `admin/product-variants` | open | 0/1 |  |  |
| `admin/products` | open | 0/25 |  |  |
| `admin/promotions` | open | 0/11 |  |  |
| `admin/property-labels` | open | 0/6 |  |  |
| `admin/refund-reasons` | open | 0/5 |  |  |
| `admin/regions` | open | 0/5 |  |  |
| `admin/reservations` | open | 0/5 |  |  |
| `admin/return-reasons` | open | 0/5 |  |  |
| `admin/returns` | open | 0/22 |  |  |
| `admin/sales-channels` | open | 0/6 |  |  |
| `admin/search` | open | 0/1 |  |  |
| `admin/search-indexes` | open | 0/3 |  |  |
| `admin/shipping-option-types` | open | 0/5 |  |  |
| `admin/shipping-options` | open | 0/6 |  |  |
| `admin/shipping-profiles` | open | 0/5 |  |  |
| `admin/stock-locations` | open | 0/8 |  |  |
| `admin/stores` | open | 0/3 |  |  |
| `admin/tax-providers` | open | 0/1 |  |  |
| `admin/tax-rates` | open | 0/7 |  |  |
| `admin/tax-regions` | open | 0/5 |  |  |
| `admin/translations` | open | 0/6 |  |  |
| `admin/uploads` | open | 0/4 |  |  |
| `admin/users` | open | 0/12 |  |  |
| `admin/views` | open | 0/9 |  |  |
| `admin/workflows-executions` | open | 0/8 |  |  |
<!-- units:end -->

## Open questions for the user

1. ADR-012: stop for a go-ahead after each unit, or only when something needs a decision?
2. ADR-013: which Admin API features can stay forwarded until the end (MFA, RBAC, translations,
   search indexes, `cloud`)?
3. ADR-014: cutover by watching the fallback log on real traffic before switching Medusa off?
4. `GET /store/product-categories` writes to the database for some `fields` (it sets every
   category's `updated_at`; see [HANDOFF.md](HANDOFF.md)). Keep it by forwarding that request (as
   now), reproduce the write in Rust, or drop it as a bug?
5. The route family cannot be listed by `rust-anything obligations` (Medusa's routes live in a
   package, not in the application's source): the list comes from `dump-routes.js` instead
   (497 endpoints). Attesting that family is the user's decision.
6. Auth settings live in `medusa-config` (token lifetime, hash parameters, methods per actor),
   which rustdusa cannot read; it assumes Medusa's defaults. Add a switch that forwards only
   `auth` (recommended), or keep the global `RUSTDUSA_PORTED=off`?
7. The fixture has no tax rate, so no tax line written by a rate can be checked. Add rates to
   `seed-extra.ts` (a default rate, a product-type rule, a combinable province region) and
   re-record every case (recommended: it unblocks taxes, then complete)?

## Out of scope

- The admin dashboard (React) and storefronts.
- A store's own routes, subscribers, jobs, modules and providers.
- Changing Medusa's schema or behavior.
