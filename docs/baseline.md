# How the numbers are measured

Measured on 2026-12-04. Every Rust number added later must be measured the same way, on the same
machine and data, or it does not go in the README.

## Setup

- Medusa 2.23.1 (`@medusajs/medusa`), started with `medusa start`, `NODE_ENV=development`, admin
  disabled, Redis event bus / workflow engine / locking on a local Redis 7.
- Node 26.8.1, one process (no cluster).
- Postgres 17 in Docker on the same machine, restored from a sanitized copy of a real store:
  702 published products, 23 categories, one region (PEN).
- Machine: Apple Silicon laptop, 8 cores. Load generator ([oha](https://github.com/hatoo/oha)) on
  the same machine.

## Method

`bench/catalog.sh`: a 200-request warm-up, then 30 s at 20 concurrent connections against
`GET /store/products?limit=12&fields=id,title,handle,thumbnail` with a publishable key, sampling
the server process's RSS and CPU every 0.5 s.

## Results

| Metric | Value |
| --- | --- |
| RSS idle (after start) | 410 MB |
| RSS peak during load | 763 MB |
| RSS after load | 745 MB |
| Throughput | 402.6 req/s (12,060 responses, all 200) |
| Latency | p50 48.9 ms, p99 65.7 ms, max 124 ms |
| CPU | 115% average, 165% peak (of 800%) |

## Ported: `GET /store/product-categories` (2026-12-04)

Same machine and database as above; Medusa restarted with the same settings; the two servers
measured back to back.
`bench/catalog.sh` with the path
`/store/product-categories?fields=*category_children, *parent_category, *parent_category.parent_category&limit=100`
(19,623-byte answer), 30 s at 20 connections.

| Metric | Medusa | rustdusa |
| --- | --- | --- |
| RSS peak | 517 MB | 12 MB |
| Throughput | 235.9 req/s (7,058 responses) | 1,044.2 req/s (31,309 responses) |
| Latency p50 / p99 | 83.6 / 112.5 ms | 18.6 / 27.8 ms |
| CPU average | 109% | 76% |

An earlier run of the same test had Postgres's statement log on (`log_statement=all`, used to read
Medusa's SQL), which slows both sides: Medusa 210.7 req/s, p50 94.7 ms, 792 MB peak; rustdusa
905.7 req/s, p50 20.9 ms, 12.8 MB peak. Only the run without the log is quoted in the README.

Idle RSS is not quoted: on macOS a Node process left idle has pages compressed, and Medusa read
328 MB before one run and 63 MB before the next. rustdusa reads 6 to 10 MB.

All responses 200. rustdusa forwarded none of them to Medusa (fallback log empty). Bodies and ETags
of Medusa and rustdusa compared byte for byte on four requests (list, by handle, by id, unknown id):
identical. rustdusa ran with a 10-connection Postgres pool and did not use a full core, so it was
likely held back by Postgres, not by its own CPU.

## Ported: `GET /store/products` (2026-12-04)

Same machine, database and method; the two servers measured back to back. The path is the
storefront's home tab: 16 product cards of one category, newest first, with prices
(`fields=*variants.calculated_price,+variants.inventory_quantity,+metadata,+tags,*categories`,
`category_id[0]=...`, `order=-created_at`), a 110,563-byte answer.

| Metric | Medusa | rustdusa |
| --- | --- | --- |
| RSS peak | 724 MB | 24 MB |
| Throughput | 46.0 req/s (1,360 responses) | 187.6 req/s (5,608 responses) |
| Latency p50 / p99 | 411.5 / 847.8 ms | 105.4 / 151.2 ms |
| CPU average | 132% | 69% |
| One request, idle | 52 to 77 ms | 18 to 22 ms |

All responses 200; rustdusa forwarded none. A run just before, on an earlier rustdusa build
that ran its queries one after another, gave Medusa 54.0 req/s, 366 ms p50, 816 MB peak, and
rustdusa 179.5 req/s, 110 ms p50, 24 MB peak.

rustdusa ran with 10 Postgres connections, Medusa's default (knex's `max: 10`). It did not use
a full core and Postgres sat near 130% of the VM's 6 CPUs, so it waited on round trips to
Postgres in Docker: with 20 connections it served 264.8 req/s (74 ms p50), with 40, 328.2 req/s
(60 ms p50), in 15 s runs. Medusa's own process was the limit on its side (132% CPU, one
Node.js event loop).

## `GET /store/products` on the generic reader (2026-12-04)

The route was then rebuilt on the generic reader (`graph.rs`), which takes any `fields`, variants
with options and managed inventory, at the cost of more and heavier queries (`to_jsonb` rows, more
checks). Same test, back to back, on a busier machine (other servers of the checker running):

| Metric | Medusa | rustdusa |
| --- | --- | --- |
| RSS peak | 805 MB | 41 MB |
| Throughput | 55.3 req/s (1,640 responses) | 154.6 req/s (4,617 responses) |
| Latency p50 / p99 | 361.8 / 412.0 ms | 128.0 / 168.0 ms |
| CPU average | 136% | 74% |

One request alone takes about 17 ms. The README quotes this run, since it is the code that is
there now; the hand-written version above was faster (187.6 req/s, 24 MB).

## Medusa in production mode (2026-12-04)

Everything above ran Medusa with `medusa start` in development mode. To check that this did not
handicap it, Medusa was also built (`medusa build`) and started from `.medusa/server` with
`NODE_ENV=production`, same database and settings, and measured the same way. Its answers were
the same bytes as rustdusa's.

| Route | Throughput | Latency p50 / p99 | RSS peak | CPU average |
| --- | --- | --- | --- | --- |
| `/store/products` (home tab) | 48.7 req/s | 386 / 1,001 ms | 882 MB | 135% |
| `/store/product-categories` | 241.7 req/s | 81.5 / 117.7 ms | 791 MB | 109% |

Within a few percent of development mode (46.0 and 235.9 req/s), with more memory. The README
compares against the development-mode runs, measured back to back with rustdusa.

## What this does not say

- Postgres CPU and memory are not counted; they stay the same whoever serves the route.
- Production mode was measured once per route (above), not back to back with rustdusa.
- A laptop is not a server. Ratios between Medusa and Rust on the same machine mean more than the
  absolute numbers.
- Medusa keeps running beside rustdusa for every route not ported and everything that writes. The
  memory a ported route saves is what Medusa would grow by while serving that route, not
  Medusa's idle footprint.
- A storefront that caches catalog pages (Next.js, a CDN) sends Medusa fewer catalog requests than
  this load test does.
