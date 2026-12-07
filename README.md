# rustdusa

**Medusa's Store API, served from Rust, one route at a time.**

[Español](README.es.md)

rustdusa is an experiment in moving the hot, read-only part of a [Medusa v2](https://github.com/medusajs/medusa)
backend to Rust, without forking Medusa and without breaking the storefront.

A small Rust server (the *front door*) sits in front of an unmodified Medusa. Each Store API route
it has ported, it answers itself; every other request (carts, checkout, payments, auth, admin) is
forwarded to Medusa unchanged. A route is switched on only after it returns the same answers as
Medusa on recorded real traffic.

> **Status: 494 of Medusa's 497 endpoints have a route in Rust, each answering the cases it fully
> understands (the rest of each is forwarded: 9.8% of the recorded cases still are): the Store API almost whole (catalog, accounts,
> sessions, the checkout with taxes and promotions, orders with totals); the Admin API's reads and
> its writes for the catalog, inventory, customers, pricing, settings, fulfillments, payments and
> the plain cases of order edits, returns, claims, exchanges and draft order edits (confirming claims, exchanges and edits still forwarded). A worker can consume
> Medusa's event bus (off by default). In production Medusa needs `@medusajs/locking-redis` and
> rustdusa `RUSTDUSA_LOCKING=redis` ([ADR-020](rust/DECISIONS.md)); the rest of the backend is mapped in [rust/MAP.md](rust/MAP.md).** Products, categories, collections, regions,
> currencies, `/store/customers/me` and `/store/carts/:id` are served from Rust and match Medusa:
> 2997/2997 cases recorded
> on a plain Medusa with rust-anything (answers, database rows and events), 101/101 reads with
> arbitrary `fields`, fifty-six write scenarios, and on a real store 67/67 recorded cases and 814 more
> requests. What Rust does not
> fully understand is still forwarded to Medusa. This README keeps
> what is measured apart from what is planned.

> rustdusa is an independent project. It is not affiliated with, endorsed by or supported by
> Medusa or its maintainers. "Medusa" is used only to say what this works with.

## Why

On a small server, Node's memory is usually the limit before the CPU is. Measured on a real
Medusa 2.23.1 store (about 700 products, 23 categories) on one laptop, same data, same request,
same load (30 s, 20 connections), Postgres not counted:

**`GET /store/products`**, the storefront's home tab (16 product cards of one category, with
prices, a 110 KB answer):

| | Medusa 2.23.1 (Node 26) | rustdusa | |
| --- | --- | --- | --- |
| Throughput | 55 req/s | **155 req/s** | ×2.8 |
| Latency p50 / p99 | 362 / 412 ms | **128 / 168 ms** | ×2.8 / ×2.5 |
| Memory, peak under load | 805 MB RSS | **41 MB RSS** | ×20 |
| CPU, average | 136% | 74% | |

With the same 10 Postgres connections Medusa uses. rustdusa waits on Postgres, not on its CPU.
This is the generic reader, which takes any `fields`; an earlier hand-written version of this one
route reached 188 req/s with 24 MB.

**`GET /store/product-categories`** with the storefront's `fields` and `limit=100` (a 19.6 KB answer):

| | Medusa 2.23.1 (Node 26) | rustdusa | |
| --- | --- | --- | --- |
| Throughput | 236 req/s | **1,044 req/s** | ×4.4 |
| Latency p50 / p99 | 84 / 112 ms | **18.6 / 27.8 ms** | ×4.5 / ×4.0 |
| Memory, peak under load | 517 MB RSS | **12 MB RSS** | ×43 |
| CPU, average | 109% | 76% | |

Same bodies and ETags, byte for byte; no request fell back to Medusa during the run. Medusa's peak
memory moved between runs (517 MB here, 792 MB in an earlier run), rustdusa's did not.

How these were measured, and what they do not say: [docs/baseline.md](docs/baseline.md).

**Read this before quoting the ×20 or ×43.** Medusa still runs next to rustdusa for everything that
writes, so its idle memory does not go away. What a ported route saves is the memory and CPU
Medusa would spend *serving that route under load*, and the latency of each answer.

## What is in scope

**Ported first (reads, no side effects):**

- ✅ `GET /store/product-categories`, `GET /store/product-categories/:id`
- ✅ `GET /store/products`, with any `fields`, variant options and managed inventory
- ✅ `GET /store/collections`, `GET /store/collections/:id`
- ✅ `GET /store/regions`, `GET /store/regions/:id`, `GET /store/currencies`, `GET /store/currencies/:code`
- ✅ `GET /store/product-tags`, `/store/product-types`, `/store/product-options` (and `/:id`)
- ✅ `GET /store/customers/me` and its addresses, for a customer's bearer token
- ✅ `GET /store/products/:id`, `/store/product-variants` (and `/:id`), `/store/return-reasons`
  (and `/:id`)
- ✅ `GET /store/shipping-options?cart_id=` (flat prices) and `GET /store/payment-providers`
- ✅ `POST /auth/customer/emailpass` (login), `.../register` and `POST /auth/token/refresh`: the
  same scrypt hashes and JWTs as Medusa, accepted both ways
- ✅ Cart writes on a plain cart: `POST /store/carts` (empty or with items), `POST /store/carts/:id`
  (email, metadata, addresses), `POST /store/carts/:id/line-items` (new or merged variant),
  changing or removing a line item, `POST /store/carts/:id/shipping-methods`,
  `POST /store/carts/:id/taxes` (no rate): the rows, and Medusa's events published on its Redis bus
- ✅ `POST /store/payment-collections` and its payment sessions with `pp_system_default`
- ✅ `POST /store/customers`, `POST /store/customers/me` and the customer's addresses
- ✅ `GET /store/carts/:id`, with totals in exact decimals and the customer, region, products,
  promotions and payment collection reached through Medusa's links
- Next, in [rust/MAP.md](rust/MAP.md): the rest of the Store API (carts, checkout, orders),
  auth, workers and the Admin API.

**Still in Medusa today:** carts, checkout, payments, orders, auth, the admin, workflows,
subscribers and jobs. The plan is to port all of Medusa's own backend, phase by phase; a store's
own code (its routes, subscribers, payment provider) is not part of rustdusa.

### One reader instead of 300 routes

Medusa's routes are mostly the same thing: pick the fields, load an entity and its relations,
write JSON. rustdusa does not repeat that per route. `reference/` holds a plain Medusa that dumps
its own data model (126 entities) and the query config of its routes as JSON; `fields.rs` ports
Medusa's field selection (tested on 510 cases produced by Medusa's own code); `graph.rs` reads any
entity the way Medusa's ORM does and writes Medusa's keys in Medusa's order. A ported read route
is a filter, a page and a few lines of what is special about it.

## How a route is ported

1. **Record.** Real requests to the original Medusa are recorded with their responses, using
   [rust-anything](https://github.com/erkamyaman/rust-anything) (`app record --http`), against a
   disposable copy of the database.
2. **Port.** The route is written in Rust (axum + sqlx on the same Postgres schema). No amount is
   computed: prices are copied from Postgres and written the way Medusa writes them.
3. **Check.** Every recorded case must match (`tools/replay.sh`, rust-anything's `app replay`):
   status, body, headers, and the database rows and events the request leaves. Reads are also
   compared byte for byte on running servers (`tools/compare_reads.py`), and chained writes as
   scenarios (`tools/check.sh`): same answers, same rows, same events.
4. **Switch on.** The front door serves that route; everything else still goes to Medusa. The
   fallback rate is tracked until the catalog no longer touches Node.

### Only what it fully understands

A ported route answers a request only when it understands all of it: a live publishable key, no
`Origin` (CORS), no `If-None-Match`, no requested locale, and only the query parameters it was
checked against. Anything else (an unknown parameter, `q`, `order`, operators, a missing key) goes
to Medusa, which keeps its own validation and errors. `RUSTDUSA_PORTED=off` forwards everything.

A request answered in Rust never reaches Medusa's middlewares: if your Medusa counts requests,
logs them or adds headers in a custom middleware, it will not see the ported ones.

Medusa's own quirks are kept, on purpose, so the storefront sees no difference. They are listed
per route in [docs/routes.md](docs/routes.md).

## Layout

```
rust/app   the front door (axum + sqlx), ported routes in src/store/
bench/                   load test used for every number in this README
docs/baseline.md         how every number was measured
docs/routes.md           what each ported route does, Medusa quirks included
```

## Run

Requires Rust 1.85+ (edition 2024).

```sh
export DATABASE_URL=postgres://...      # Medusa's database (read only)
export MEDUSA_URL=http://127.0.0.1:9000 # the Medusa backend everything else goes to
cargo run --release -p rustdusa-server  # listens on 127.0.0.1:9200 (PORT to change)
```

Point the storefront's backend URL at rustdusa instead of Medusa.

Benchmark a Medusa (or rustdusa) Store API:

```sh
PK=<publishable key> ./bench/catalog.sh http://127.0.0.1:9000 <pid>
```

## Safety

Recording runs the real Medusa. Point it at a **copy** of your database, with payment and email
providers disabled, never at production.

## License

MIT. Medusa is MIT-licensed as well; no Medusa code is copied here.
