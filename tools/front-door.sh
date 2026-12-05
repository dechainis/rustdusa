#!/usr/bin/env bash
# The build, as rust-anything starts it for `app replay --build`: rustdusa on PORT, in front of a
# Medusa of its own (on PORT + 1) on the same cases database, which answers what is not ported.
set -euo pipefail
cd "$(dirname "$0")/.."
DEFAULT_PG_URL='postgres://postgres:postgres@127.0.0.1:5432/{db}'
DEFAULT_REDIS_URL='redis://127.0.0.1:6379/{n}'
PG_URL=${RUSTDUSA_PG_URL:-$DEFAULT_PG_URL}
REDIS_URL=${RUSTDUSA_REDIS_URL:-$DEFAULT_REDIS_URL}
DB_URL=${PG_URL/\{db\}/rustdusa_cases${RUSTDUSA_SLOT:-}}
REDIS=${REDIS_URL/\{n\}/3}
SIDE=$((PORT + 1))
mkdir -p target/cases
# A Medusa left over from a start that was killed.
if [ -f target/cases/medusa.pid ]; then kill "$(cat target/cases/medusa.pid)" 2>/dev/null || true; fi
tools/ref-medusa.sh "$SIDE" "$DB_URL" "$REDIS" "$PWD/target/cases/events.jsonl" > target/cases/medusa.log 2>&1 &
MEDUSA=$!
echo "$MEDUSA" > target/cases/medusa.pid
trap 'kill $MEDUSA 2>/dev/null || true' EXIT INT TERM
for _ in $(seq 1 120); do
  curl -sf "http://127.0.0.1:$SIDE/health" > /dev/null && break
  sleep 0.5
done
RUSTDUSA_MARK=0 tools/rust-server.sh "$PORT" "$DB_URL" "http://127.0.0.1:$SIDE" "$REDIS" "${RUST_ANYTHING_FALLBACK_LOG:-}" &
RUST=$!
trap 'kill $RUST $MEDUSA 2>/dev/null || true' EXIT INT TERM
wait $RUST
