#!/usr/bin/env bash
# Runs scenarios (all of scenarios/*.json, or the ones given) through tools/scenario_diff.py:
# the plain Medusa of reference/ against rustdusa in front of it, from copies of a seeded database.
#
# Local setup, once:
#   docker run -d --name rustdusa-pg -e POSTGRES_PASSWORD=postgres -p 5432:5432 postgres:17
#   docker run -d --name rustdusa-redis -p 6379:6379 redis:7
#   (cd reference && npm install)
#   tools/db.py load        # the committed fixture (rust/fixtures/) as the template database
#
# The fixture is the starter's seed, seed-extra.ts and tools/fixture_steps.py; tools/make-fixture.sh
# rebuilds it from nothing.
#
# Environment (defaults match the setup above):
#   RUSTDUSA_PG_CONTAINER, RUSTDUSA_REDIS_CONTAINER, RUSTDUSA_TEMPLATE,
#   RUSTDUSA_PG_URL (with {db}), RUSTDUSA_REDIS_URL (with {n}), RUSTDUSA_LOGS
#   RUSTDUSA_SLOT=1..19: its own databases and ports, to run several checkouts at once (give each
#   its own Redis too: the bus queue has one name)
set -euo pipefail
cd "$(dirname "$0")/.."
PG=${RUSTDUSA_PG_CONTAINER:-rustdusa-pg}
REDIS=${RUSTDUSA_REDIS_CONTAINER:-rustdusa-redis}
TEMPLATE=${RUSTDUSA_TEMPLATE:-rustdusa_fixture}
DEFAULT_PG_URL='postgres://postgres:postgres@127.0.0.1:5432/{db}'
DEFAULT_REDIS_URL='redis://127.0.0.1:6379/{n}'
PG_URL=${RUSTDUSA_PG_URL:-$DEFAULT_PG_URL}
REDIS_URL=${RUSTDUSA_REDIS_URL:-$DEFAULT_REDIS_URL}
LOGS=${RUSTDUSA_LOGS:-target/check}
mkdir -p "$LOGS"
cargo build --release -q

SLOT_ARGS=()
if [ -n "${RUSTDUSA_SLOT:-}" ]; then
  S=$RUSTDUSA_SLOT
  B=$((9500 + S * 10))
  SLOT_ARGS=(--prefix "sdiff$S" --ports "$((B + 1)),$((B + 2)),$((B + 3))")
fi
if [ $# -eq 0 ]; then set -- scenarios/*.json; fi
failed=0
for scenario in "$@"; do
  echo "== $scenario"
  python3 tools/scenario_diff.py "$scenario" \
    --template "$TEMPLATE" --container "$PG" --redis-container "$REDIS" \
    --db-url "$PG_URL" --redis-url "$REDIS_URL" --logs "$LOGS" \
    --medusa-cmd "'$PWD/tools/ref-medusa.sh' {port} {db_url} {redis_url} {event_log}" \
    --rust-cmd "'$PWD/tools/rust-server.sh' {port} {db_url} {medusa_url} {redis_url} {fallback_log}" \
    --migrate-cmd "'$PWD/tools/ref-migrate.sh' {db_url}" \
    --var-sql "PK=select token from api_key where type = 'publishable' and deleted_at is null order by id limit 1" \
    ${SLOT_ARGS[@]+"${SLOT_ARGS[@]}"} ${CHECK_ARGS:-} || failed=1
done
exit $failed
