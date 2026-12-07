#!/usr/bin/env bash
# The build for `app replay --build` without Node (ADR-014): rustdusa alone on PORT, on the cases
# database, forwarding to a port where nothing listens (so every forwarded request fails with
# `502 upstream unavailable`), and with its own worker (`RUSTDUSA_WORKER=on`) consuming the bus
# and writing the cases' event log that tools/db.py reads, as the reference's `record-events`
# subscriber does behind tools/front-door.sh. tools/no-node-check.sh runs it.
set -euo pipefail
cd "$(dirname "$0")/.."
DEFAULT_PG_URL='postgres://postgres:postgres@127.0.0.1:5432/{db}'
DEFAULT_REDIS_URL='redis://127.0.0.1:6379/{n}'
PG_URL=${RUSTDUSA_PG_URL:-$DEFAULT_PG_URL}
REDIS_URL=${RUSTDUSA_REDIS_URL:-$DEFAULT_REDIS_URL}
DB_URL=${PG_URL/\{db\}/rustdusa_cases${RUSTDUSA_SLOT:-}}
REDIS=${REDIS_URL/\{n\}/3}
# Where tools/front-door.sh starts its Medusa; here nothing must answer.
DEAD=$((PORT + 1))
if curl -s -o /dev/null --max-time 2 "http://127.0.0.1:$DEAD/"; then
  echo "no-node-door: something answers on port $DEAD, the dead upstream" >&2
  exit 1
fi
mkdir -p target/cases
# A job a previous run left in the queue would be logged as one of this run's events.
if [ -n "${RUSTDUSA_REDIS_CONTAINER:-}" ]; then
  docker exec "$RUSTDUSA_REDIS_CONTAINER" redis-cli -n 3 flushdb > /dev/null
fi
RUSTDUSA_MARK=0 RUSTDUSA_WORKER=on EVENT_LOG="$PWD/target/cases/events.jsonl" \
  exec tools/rust-server.sh "$PORT" "$DB_URL" "http://127.0.0.1:$DEAD" "$REDIS" "${RUST_ANYTHING_FALLBACK_LOG:-}"
