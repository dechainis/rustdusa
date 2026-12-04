# Plan: all of Medusa's backend in Rust

The catalog reads are done ([routes.md](routes.md)). The goal now is the whole backend: the Store
API, the Admin API, auth, workflows, the event bus, subscribers and scheduled jobs, until Node no
longer runs. The admin dashboard (React) is a frontend and stays as it is: it calls the Admin API,
which rustdusa has to serve.

## What there is to replace

Measured on Medusa 2.23.1 and one real store built on it:

| Part | Size |
| --- | --- |
| Store API routes | 48 (plus the store's own, ~20) |
| Admin API routes | 257 |
| Auth routes | 16 |
| `@medusajs/core-flows` (workflows: cart, checkout, orders, returns...) | ~53,000 lines of compiled JS |
| Commerce modules (order, payment, fulfillment, product, pricing, inventory, auth, cart, customer) | ~29,000 lines |
| `@medusajs/utils` + `@medusajs/framework` | ~32,000 lines |
| Workflow engine and event bus on Redis (BullMQ) | ~2,400 lines |
| The store's own code: subscribers, jobs, modules (payments, invoicing, email) | ~7,000 lines |

This is months of work, not days. It is done in phases; each phase ends with Rust serving
something that Medusa served before, checked against Medusa.

## The rules that do not change

- **Same database, same schema.** Medusa and rustdusa share Postgres for the whole migration, so
  either can serve any request at any time, and going back is switching a route off.
- **Same answers.** A route is switched on only after it gives Medusa's answers, and leaves the
  database as Medusa leaves it.
- **Same events.** While any Node subscriber still runs, a write served by Rust must publish the
  event Medusa would (`cart.created`, `order.placed`...) on the same Redis bus, or the subscriber
  is ported first.
- **Payments last to change, first to test.** Nothing that charges money is switched on without
  sandbox runs end to end.

## Phases

0. **A checker for writes.** Recording single requests is enough for reads, not for writes: a
   write changes the database, generates ids and feeds the next request. The checker runs the
   same scenario (create a cart, add an item, ...) twice from the same copy of the database, once
   against Medusa alone and once against rustdusa in front of its own Medusa, maps generated ids
   between the two runs, and compares every answer and the rows each run left behind.
1. **Auth.** Verify Medusa's JWTs and sessions (needed by every customer and admin route), then
   login, register and the store's OTP, writing the same password hashes.
2. **Customer reads.** `/store/customers/me`, `/store/orders`, `/store/orders/:id`, the store's
   own read routes.
3. **Cart.** Create, update, line items, shipping methods, totals (taxes, promotions), with the
   `cart.*` events.
4. **Checkout.** Payment sessions (MercadoPago, sandbox), cart completion into an order,
   inventory reservations, `order.placed`. Highest risk.
5. **Workers.** The event bus consumer, subscribers (emails, billing documents, catalog cache) and
   scheduled jobs in Rust. After this, Node only serves what is not ported.
6. **Admin API.** By what the dashboard calls most: products, orders, customers, inventory,
   pricing, then the rest. Order edits, returns and claims last.
7. **Node off.** When the fallback log stays empty under real traffic.

## Status

| Phase | State |
| --- | --- |
| Catalog reads | done (67/67 recorded, 814 compared) |
| 0. Checker for writes | done: [`tools/scenario_diff.py`](../tools/scenario_diff.py); a cart scenario (create, add items, change quantity, email, shipping options, remove) gives the same 8 answers and the same rows in 6 tables when rustdusa forwards it, and a planted change is caught. Not compared yet: events published on Redis |
| 1 to 7 | not started |
