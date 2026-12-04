# Plan: all of Medusa's backend in Rust

The catalog reads are done ([routes.md](routes.md)). The goal now is the whole backend: the Store
API, the Admin API, auth, workflows, the event bus, subscribers and scheduled jobs, until Node no
longer runs. The admin dashboard (React) is a frontend and stays as it is: it calls the Admin API,
which rustdusa has to serve.

## What there is to replace

Measured on Medusa 2.23.1 and one real store built on it:

| Part | Size |
| --- | --- |
| Store API routes | 48 |
| Admin API routes | 257 |
| Auth routes | 16 |
| `@medusajs/core-flows` (workflows: cart, checkout, orders, returns...) | ~53,000 lines of compiled JS |
| Commerce modules (order, payment, fulfillment, product, pricing, inventory, auth, cart, customer) | ~29,000 lines |
| `@medusajs/utils` + `@medusajs/framework` | ~32,000 lines |
| Workflow engine and event bus on Redis (BullMQ) | ~2,400 lines |

**Scope: Medusa itself, nothing store-specific.** A store's own routes, subscribers, jobs and
modules (its payment or email provider, its custom tables) are not part of rustdusa. They are
wired in by each store once rustdusa covers Medusa; until then they keep running in that store's
Medusa, behind the front door.

This is months of work, not days. It is done in phases; each phase ends with Rust serving
something that Medusa served before, checked against Medusa.

## The rules that do not change

- **Same database, same schema.** Medusa and rustdusa share Postgres for the whole migration, so
  either can serve any request at any time, and going back is switching a route off.
- **Same answers.** A route is switched on only after it gives Medusa's answers, and leaves the
  database as Medusa leaves it.
- **Same events.** A write served by Rust publishes the event Medusa would (`cart.created`,
  `order.placed`...) on the same Redis bus, so subscribers still running in Node, a store's own
  included, keep working.
- **Payments last to change, first to test.** Nothing that charges money is switched on without
  sandbox runs end to end.

## Phases

0. **A checker for writes.** Recording single requests is enough for reads, not for writes: a
   write changes the database, generates ids and feeds the next request. The checker runs the
   same scenario (create a cart, add an item, ...) twice from the same copy of the database, once
   against Medusa alone and once against rustdusa in front of its own Medusa, maps generated ids
   between the two runs, and compares every answer and the rows each run left behind.
1. **Auth.** Verify Medusa's JWTs and sessions (needed by every customer and admin route), then
   Medusa's auth routes (emailpass login, register, password reset), writing the same password
   hashes.
2. **Customer reads.** `/store/customers/me`, `/store/orders`, `/store/orders/:id`.
3. **Cart.** Create, update, line items, shipping methods, totals (taxes, promotions), with the
   `cart.*` events.
4. **Checkout.** Payment sessions through Medusa's payment provider interface (checked with its
   built-in `system` provider), cart completion into an order, inventory reservations,
   `order.placed`. Highest risk.
5. **Workers.** The event bus, the workflow engine and Medusa's own subscribers and jobs in Rust.
6. **Admin API.** By what the dashboard needs for daily work: products, orders, customers,
   inventory, pricing, then the rest. Order edits, returns and claims last.
7. **Node off** for Medusa's own code, when the fallback log stays empty under real traffic. A
   store's own code is then wired in on top of rustdusa.

These phases are checked against a plain Medusa 2.23.1 with the official seed data
([`reference/`](../reference)), so a store's customizations never end up copied into rustdusa.
The catalog was checked against a real store whose customizations do not touch those routes.

## Status

| Phase | State |
| --- | --- |
| Catalog reads | done (67/67 recorded, 814 compared) |
| 0. Checker for writes | done: `tools/check.sh` runs `scenarios/*.json` through [`tools/scenario_diff.py`](../tools/scenario_diff.py) against the plain Medusa in [`reference/`](../reference). It compares answers, changed rows and published events, and says which steps rustdusa answered. A planted change is caught |
| Generic reader | done for one module at a time: `fields.rs` (510 golden cases from Medusa), `graph.rs`, the model and route configs dumped from `reference/`. 101/101 reads identical on the plain Medusa. Links between modules are still per route |
| 1. Auth | started: bearer JWTs are verified (`auth.rs`); login, register, sessions and API keys are still Medusa's |
| 2. Customer reads | started: `GET /store/customers/me` and its addresses; orders not yet |
| 3 to 7 | not started |
