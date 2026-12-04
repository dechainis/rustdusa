# rustdusa

**Medusa's Store API, served from Rust, one route at a time.**

[Español](README.es.md)

rustdusa is an experiment in moving the hot, read-only part of a [Medusa v2](https://github.com/medusajs/medusa)
backend to Rust, without forking Medusa and without breaking the storefront.

A small Rust server (the *front door*) sits in front of an unmodified Medusa. Each Store API route
it has ported, it answers itself; every other request (carts, checkout, payments, auth, admin) is
forwarded to Medusa unchanged. A route is switched on only after it returns the same answers as
Medusa on recorded real traffic.

> **Status: day one.** The Rust server only answers `/health`. No Medusa route is ported yet.
> This README says what is measured and what is planned, and keeps the two apart.

> rustdusa is an independent project. It is not affiliated with, endorsed by or supported by
> Medusa or its maintainers. "Medusa" is used only to say what this works with.

## Why

On a small server, Node's memory is usually the limit before the CPU is. Measured on a real
Medusa 2.23.1 store (about 700 products) on a laptop:

| | Medusa 2.23.1 (Node 26) |
| --- | --- |
| Memory, idle | **410 MB** RSS |
| Memory, peak under load | **763 MB** RSS |
| `GET /store/products?limit=12`, 20 connections, 30 s | 403 req/s, p50 49 ms, p99 66 ms |
| CPU under that load | ~1.15 cores (one Node process) |

How it was measured, and what it does not say: [docs/baseline.md](docs/baseline.md).

The goal is to serve the catalog (products, categories, collections, search) from Rust with a
fraction of that memory, using every core in one process, while Medusa keeps doing everything
that writes. The Rust numbers go in this table only once a ported route passes its checks and is
measured on the same data and the same machine.

## What is in scope

**Ported first (reads, no side effects):**

- `GET /store/products`, `GET /store/products/:id`
- `GET /store/product-categories`, `GET /store/collections`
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

## Layout

```
crates/rustdusa-server   the front door (axum)
bench/                   load test used for every number in this README
docs/baseline.md         how the Medusa baseline was measured
```

## Run

Requires Rust 1.85+ (edition 2024).

```sh
cargo run --release -p rustdusa-server   # listens on 127.0.0.1:9200 (PORT to change)
curl localhost:9200/health
```

Benchmark a Medusa (or rustdusa) Store API:

```sh
PK=<publishable key> ./bench/catalog.sh http://127.0.0.1:9000 <pid>
```

## Safety

Recording runs the real Medusa. Point it at a **copy** of your database, with payment and email
providers disabled, never at production.

## License

MIT. Medusa is MIT-licensed as well; no Medusa code is copied here.
