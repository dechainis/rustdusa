#!/usr/bin/env bash
# Checks rustdusa's worker on the two subscribers of a plain Medusa (order.created,
# payment.webhook_received) against Medusa's worker. See tools/subscribers_check.py.
#
# Same setup and environment as tools/check.sh. With RUSTDUSA_SLOT=N it uses the databases
# subcheckN_*, Redis databases 8 and 9 of RUSTDUSA_REDIS_URL, and ports 9700 + 10 * N + 3..4.
set -euo pipefail
cd "$(dirname "$0")/.."
PG=${RUSTDUSA_PG_CONTAINER:-rustdusa-pg}
REDIS=${RUSTDUSA_REDIS_CONTAINER:-rustdusa-redis}
TEMPLATE=${RUSTDUSA_TEMPLATE:-rustdusa_fixture}
DEFAULT_PG_URL='postgres://postgres:postgres@127.0.0.1:5432/{db}'
DEFAULT_REDIS_URL='redis://127.0.0.1:6379/{n}'
PG_URL=${RUSTDUSA_PG_URL:-$DEFAULT_PG_URL}
REDIS_URL=${RUSTDUSA_REDIS_URL:-$DEFAULT_REDIS_URL}
LOGS=${RUSTDUSA_LOGS:-target/subscribers-check}
S=${RUSTDUSA_SLOT:-0}
B=$((9700 + S * 10))
cargo build --release -q
python3 tools/subscribers_check.py \
  --template "$TEMPLATE" --container "$PG" --redis-container "$REDIS" \
  --db-url "$PG_URL" --redis-url "$REDIS_URL" --logs "$LOGS" \
  --prefix "subcheck$S" --ports "$((B + 3)),$((B + 4))"
