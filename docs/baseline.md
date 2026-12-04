# Medusa baseline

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

## What this does not say

- Postgres CPU and memory are not counted; they stay the same whoever serves the route.
- `NODE_ENV=production` and a `medusa build` output may change Medusa's numbers. A production-mode
  baseline will be added next to this one.
- A laptop is not a server. Ratios between Medusa and Rust on the same machine mean more than the
  absolute numbers.
- The Rust skeleton's own footprint (about 3 MB idle answering only `/health`) is not compared
  here: it does no database work yet, so the comparison would be meaningless.
