# rustdusa

**Medusa's Store API, served from Rust, one route at a time.**

[Español](README.es.md)

rustdusa is an experiment in moving the hot, read-only part of a [Medusa v2](https://github.com/medusajs/medusa)
backend to Rust, without forking Medusa and without breaking the storefront.

A small Rust server (the *front door*) sits in front of an unmodified Medusa. Each Store API route
it has ported, it answers itself; every other request (carts, checkout, payments, auth, admin) is
forwarded to Medusa unchanged. A route is switched on only after it returns the same answers as
Medusa on recorded real traffic.

> **Status: first route ported.** `GET /store/product-categories` and
> `GET /store/product-categories/:id` are served from Rust and match Medusa on every recorded case
> (14/14). Everything else is still forwarded to Medusa. This README keeps what is measured apart
> from what is planned.

> rustdusa is an independent project. It is not affiliated with, endorsed by or supported by
> Medusa or its maintainers. "Medusa" is used only to say what this works with.

## Why

On a small server, Node's memory is usually the limit before the CPU is. Measured on a real
Medusa 2.23.1 store (about 700 products, 23 categories) on one laptop, same data, same request,
same load (30 s, 20 connections), Postgres not counted:

**`GET /store/product-categories`** with the storefront's `fields` and `limit=100` (a 19.6 KB answer):

| | Medusa 2.23.1 (Node 26) | rustdusa | |
| --- | --- | --- | --- |
| Throughput | 236 req/s | **1,044 req/s** | ×4.4 |
| Latency p50 / p99 | 84 / 112 ms | **18.6 / 27.8 ms** | ×4.5 / ×4.0 |
| Memory, peak under load | 517 MB RSS | **12 MB RSS** | ×43 |
| CPU, average | 109% | 76% | |

Same bodies and ETags, byte for byte; no request fell back to Medusa during the run. Medusa's peak
memory moved between runs (517 MB here, 792 MB in an earlier run), rustdusa's did not.

**Medusa alone, `GET /store/products?limit=12`** (not ported yet): 403 req/s, p50 49 ms, p99 66 ms,
410 MB idle, 763 MB peak.

How these were measured, and what they do not say: [docs/baseline.md](docs/baseline.md).

**Read this before quoting the ×43.** Medusa still runs next to rustdusa for everything that
writes, so its idle memory does not go away. What a ported route saves is the memory and CPU
Medusa would spend *serving that route under load*, and the latency of each answer.

## What is in scope

**Ported first (reads, no side effects):**

- ✅ `GET /store/product-categories`, `GET /store/product-categories/:id`
- `GET /store/products`, `GET /store/products/:id`
- `GET /store/collections`
- `GET /store/regions`, `GET /store/currencies`

**Stays in Medusa:** carts, checkout, payments, orders, customers and auth, the admin, workflows,
subscribers, jobs and plugins. Medusa's module system, dependency injection and workflow engine
are not reimplemented.

## How a route is ported

1. **Record.** Real requests to the original Medusa are recorded with their responses, using
   [rust-anything](https://github.com/erkamyaman/rust-anything) (`app record --http`), against a
   disposable copy of the database.
2. **Port.** The route is written in Rust (axum + sqlx on the same Postgres schema). Money stays
   exact (decimal, never `f64`).
3. **Check.** Every recorded case must match: status, body and headers that matter. Volatile
   fields (timestamps, generated ids) are normalized on both sides.
4. **Switch on.** The front door serves that route; everything else still goes to Medusa. The
   fallback rate is tracked until the catalog no longer touches Node.

### Only what it fully understands

A ported route answers a request only when it understands all of it: a live publishable key, no
`Origin` (CORS), no `If-None-Match`, no requested locale, and only the query parameters it was
checked against. Anything else (an unknown parameter, `q`, `order`, operators, a missing key) goes
to Medusa, which keeps its own validation and errors. `RUSTDUSA_PORTED=off` forwards everything.

Medusa's own quirks are kept, on purpose, so the storefront sees no difference. They are listed
per route in [docs/routes.md](docs/routes.md).

## Layout

```
crates/rustdusa-server   the front door (axum + sqlx), ported routes in src/store/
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
