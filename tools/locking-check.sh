#!/usr/bin/env bash
# Checks that rustdusa's cart writes (RUSTDUSA_LOCKING=redis) and a Medusa that locks with
# @medusajs/locking-redis share the cart lock; with --provider postgres, RUSTDUSA_LOCKING=postgres
# and @medusajs/locking-postgres. See tools/locking_check.py; extra arguments (--provider,
# --rounds N, --control) are passed on.
#
# Same setup and environment as tools/check.sh. With RUSTDUSA_SLOT=N it uses the database
# lockcheckN_lock, Redis database 7 of RUSTDUSA_REDIS_URL, and ports 9700 + 10 * N + 1..2.
set -euo pipefail
cd "$(dirname "$0")/.."
PG=${RUSTDUSA_PG_CONTAINER:-rustdusa-pg}
REDIS=${RUSTDUSA_REDIS_CONTAINER:-rustdusa-redis}
TEMPLATE=${RUSTDUSA_TEMPLATE:-rustdusa_fixture}
DEFAULT_PG_URL='postgres://postgres:postgres@127.0.0.1:5432/{db}'
DEFAULT_REDIS_URL='redis://127.0.0.1:6379/{n}'
PG_URL=${RUSTDUSA_PG_URL:-$DEFAULT_PG_URL}
REDIS_URL=${RUSTDUSA_REDIS_URL:-$DEFAULT_REDIS_URL}
LOGS=${RUSTDUSA_LOGS:-target/locking-check}
S=${RUSTDUSA_SLOT:-0}
B=$((9700 + S * 10))
cargo build --release -q
python3 tools/locking_check.py \
  --template "$TEMPLATE" --container "$PG" --redis-container "$REDIS" \
  --db-url "$PG_URL" --redis-url "$REDIS_URL" --logs "$LOGS" \
  --prefix "lockcheck$S" --ports "$((B + 1)),$((B + 2))" "$@"
