#!/usr/bin/env bash
# The original, as rust-anything starts it: the plain Medusa of reference/ on the cases database.
# PORT comes from rust-anything. See tools/record.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
DEFAULT_PG_URL='postgres://postgres:postgres@127.0.0.1:5432/{db}'
DEFAULT_REDIS_URL='redis://127.0.0.1:6379/{n}'
PG_URL=${RUSTDUSA_PG_URL:-$DEFAULT_PG_URL}
REDIS_URL=${RUSTDUSA_REDIS_URL:-$DEFAULT_REDIS_URL}
mkdir -p target/cases
exec tools/ref-medusa.sh "$PORT" "${PG_URL/\{db\}/rustdusa_cases${RUSTDUSA_SLOT:-}}" "${REDIS_URL/\{n\}/3}" "$PWD/target/cases/events.jsonl"
