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
307 of 497 endpoints answered by rustdusa (61.8%).

| Unit | State | Endpoints | Claimed by | Notes |
| --- | --- | --- | --- | --- |
| `store/carts` | done | 12/12 | session 2026-12-05 | every route answered for its plain case (taxes with rates, promotions of one code, completion with the system provider); the rest forwarded. Next: several promotions, gift cards and credit lines, other payment providers |
| `store/collections` | done | 2/2 |  |  |
| `store/currencies` | done | 2/2 |  |  |
| `store/customers` | done | 8/8 |  |  |
| `store/locales` | done | 1/1 |  |  |
| `store/orders` | partial | 5/6 |  |  |
| `store/payment-collections` | done | 3/3 |  |  |
| `store/payment-providers` | done | 1/1 |  |  |
| `store/product-categories` | done | 2/2 |  |  |
| `store/product-options` | done | 2/2 |  |  |
| `store/product-tags` | done | 2/2 |  |  |
| `store/product-types` | done | 2/2 |  |  |
| `store/product-variants` | done | 2/2 |  |  |
| `store/products` | done | 2/2 |  |  |
| `store/regions` | done | 2/2 |  |  |
| `store/return-reasons` | done | 2/2 |  |  |
| `store/returns` | done | 1/1 |  |  |
| `store/search` | done | 1/1 |  |  |
| `store/shipping-options` | done | 2/2 |  |  |
| `auth` | partial | 15/20 |  |  |
| `hooks` | open | 0/1 |  |  |
| `cloud` | open | 0/2 |  |  |
| `rbac` | open | 0/24 |  |  |
| `admin/api-keys` | done | 7/7 |  |  |
| `admin/audit-logs` | open | 0/2 |  |  |
| `admin/campaigns` | done | 6/6 |  |  |
| `admin/claims` | open | 0/21 |  |  |
| `admin/collections` | partial | 3/6 |  |  |
| `admin/currencies` | done | 2/2 |  |  |
| `admin/customer-groups` | done | 6/6 |  |  |
| `admin/customers` | partial | 11/12 |  |  |
| `admin/draft-orders` | partial | 3/21 |  |  |
| `admin/exchanges` | open | 0/18 |  |  |
| `admin/feature-flags` | open | 0/1 |  |  |
| `admin/fulfillment-providers` | done | 2/2 |  |  |
| `admin/fulfillment-sets` | done | 5/5 |  |  |
| `admin/fulfillments` | open | 0/3 |  |  |
| `admin/index` | open | 0/2 |  |  |
| `admin/inventory-items` | partial | 9/12 |  |  |
| `admin/invites` | done | 6/6 |  |  |
| `admin/layouts` | partial | 2/4 |  |  |
| `admin/locales` | done | 2/2 |  |  |
| `admin/modules` | open | 0/1 |  |  |
| `admin/notifications` | done | 2/2 |  |  |
| `admin/order-changes` | done | 1/1 |  |  |
| `admin/order-edits` | partial | 8/11 |  |  |
| `admin/orders` | partial | 12/20 |  |  |
| `admin/payment-collections` | done | 4/4 |  |  |
| `admin/payments` | partial | 4/5 |  |  |
| `admin/plugins` | open | 0/1 |  |  |
| `admin/price-lists` | partial | 6/8 |  |  |
| `admin/price-preferences` | done | 5/5 |  |  |
| `admin/product-categories` | partial | 5/6 |  |  |
| `admin/product-options` | partial | 8/9 |  |  |
| `admin/product-tags` | partial | 2/5 |  |  |
| `admin/product-types` | partial | 2/5 |  |  |
| `admin/product-variants` | done | 1/1 |  |  |
| `admin/products` | partial | 4/25 |  |  |
| `admin/promotions` | partial | 10/11 |  |  |
| `admin/property-labels` | open | 0/6 |  |  |
| `admin/refund-reasons` | done | 5/5 |  |  |
| `admin/regions` | done | 5/5 |  |  |
| `admin/reservations` | done | 5/5 |  |  |
| `admin/return-reasons` | done | 5/5 |  |  |
| `admin/returns` | done | 22/22 |  |  |
| `admin/sales-channels` | done | 6/6 |  |  |
| `admin/search` | open | 0/1 |  |  |
| `admin/search-indexes` | open | 0/3 |  |  |
| `admin/shipping-option-types` | done | 5/5 |  |  |
| `admin/shipping-options` | done | 6/6 |  |  |
| `admin/shipping-profiles` | done | 5/5 |  |  |
| `admin/stock-locations` | done | 8/8 |  |  |
| `admin/stores` | done | 3/3 |  |  |
| `admin/tax-providers` | done | 1/1 |  |  |
| `admin/tax-rates` | done | 7/7 |  |  |
| `admin/tax-regions` | done | 5/5 |  |  |
| `admin/translations` | partial | 1/6 |  |  |
| `admin/uploads` | open | 0/4 |  |  |
| `admin/users` | partial | 8/12 |  |  |
| `admin/views` | open | 0/9 |  |  |
| `admin/workflows-executions` | partial | 3/8 |  |  |
<!-- units:end -->

## Open questions for the user

1. Decided 2026-12-06: no stop between units ([ADR-023](DECISIONS.md)).
2. Decided 2026-12-06: every Admin API feature is ported, MFA, RBAC, translations, search
   indexes and `cloud` included ([ADR-023](DECISIONS.md)).
3. Decided 2026-12-06: no cutover before everything is ported and rustdusa is validated as
   Medusa on its own ([ADR-014](DECISIONS.md)).
4. Decided 2026-12-06: `GET /store/product-categories` writing every category's `updated_at` for
   some `fields` is reproduced in Rust ([ADR-023](DECISIONS.md)); forwarded until then.
5. The route family cannot be listed by `rust-anything obligations` (Medusa's routes live in a
   package, not in the application's source): the list comes from `dump-routes.js` instead
   (497 endpoints). Attesting that family is the user's decision.
6. Decided 2026-12-05: `RUSTDUSA_AUTH=off` forwards only `auth` ([ADR-016](DECISIONS.md)).
7. Decided 2026-12-05: the fixture has tax rates (Italy, a country no earlier case uses).
8. Decided 2026-12-06: Rust keeps answering a secret key's stored hash for
   `GET /admin/api-keys?fields=id,token`, as Medusa does ([ADR-023](DECISIONS.md)).

## Out of scope

- The admin dashboard (React) and storefronts.
- A store's own routes, subscribers, jobs, modules and providers.
- Changing Medusa's schema or behavior.
