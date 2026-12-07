#!/usr/bin/env bash
# Checks the workflow execution event streams and the timestamps (read in Node's local time
# zone) against Medusa, in two time zones. See tools/workflows_check.py.
#
# Same setup and environment as tools/check.sh. With RUSTDUSA_SLOT=N it uses the databases
# wfcheckN_*, Redis database 7 of RUSTDUSA_REDIS_URL, and ports 9700 + 10 * N + 7..8.
set -euo pipefail
cd "$(dirname "$0")/.."
PG=${RUSTDUSA_PG_CONTAINER:-rustdusa-pg}
REDIS=${RUSTDUSA_REDIS_CONTAINER:-rustdusa-redis}
TEMPLATE=${RUSTDUSA_TEMPLATE:-rustdusa_fixture}
DEFAULT_PG_URL='postgres://postgres:postgres@127.0.0.1:5432/{db}'
DEFAULT_REDIS_URL='redis://127.0.0.1:6379/{n}'
PG_URL=${RUSTDUSA_PG_URL:-$DEFAULT_PG_URL}
REDIS_URL=${RUSTDUSA_REDIS_URL:-$DEFAULT_REDIS_URL}
LOGS=${RUSTDUSA_LOGS:-target/workflows-check}
S=${RUSTDUSA_SLOT:-0}
B=$((9700 + S * 10))
cargo build --release -q
python3 tools/workflows_check.py \
  --template "$TEMPLATE" --container "$PG" --redis-container "$REDIS" \
  --db-url "$PG_URL" --redis-url "$REDIS_URL" --logs "$LOGS" \
  --prefix "wfcheck$S" --ports "$((B + 7)),$((B + 8))"
