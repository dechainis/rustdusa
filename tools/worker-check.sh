#!/usr/bin/env bash
# Checks rustdusa's bus worker (RUSTDUSA_WORKER=on, Medusa in `server` mode) against Medusa's own
# worker (`shared` mode) on scenarios (all of scenarios/*.json, or the ones given): same answers,
# rows and logged events, and every BullMQ job completed exactly once. See tools/worker_check.py.
#
# Same setup and environment as tools/check.sh. With RUSTDUSA_SLOT=N it uses the databases
# wcheckN_*, Redis databases 4 and 5 of RUSTDUSA_REDIS_URL, and ports 9700 + 10 * N + 1..2.
set -euo pipefail
cd "$(dirname "$0")/.."
PG=${RUSTDUSA_PG_CONTAINER:-rustdusa-pg}
REDIS=${RUSTDUSA_REDIS_CONTAINER:-rustdusa-redis}
TEMPLATE=${RUSTDUSA_TEMPLATE:-rustdusa_fixture}
DEFAULT_PG_URL='postgres://postgres:postgres@127.0.0.1:5432/{db}'
DEFAULT_REDIS_URL='redis://127.0.0.1:6379/{n}'
PG_URL=${RUSTDUSA_PG_URL:-$DEFAULT_PG_URL}
REDIS_URL=${RUSTDUSA_REDIS_URL:-$DEFAULT_REDIS_URL}
LOGS=${RUSTDUSA_LOGS:-target/worker-check}
S=${RUSTDUSA_SLOT:-0}
B=$((9700 + S * 10))
mkdir -p "$LOGS"
cargo build --release -q
if [ $# -eq 0 ]; then set -- scenarios/*.json; fi
failed=0
for scenario in "$@"; do
  echo "== $scenario"
  python3 tools/worker_check.py "$scenario" \
    --template "$TEMPLATE" --container "$PG" --redis-container "$REDIS" \
    --db-url "$PG_URL" --redis-url "$REDIS_URL" --logs "$LOGS" \
    --prefix "wcheck$S" --ports "$((B + 1)),$((B + 2))" \
    --var-sql "PK=select token from api_key where type = 'publishable' and deleted_at is null order by id limit 1" \
    || failed=1
done
exit $failed
