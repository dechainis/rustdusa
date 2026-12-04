#!/usr/bin/env bash
# Records the original with rust-anything: every request of rust/inputs/*.jsonl against the plain
# Medusa, twice, with the database rows and events each one leaves (tools/db.py). The cases go to
# rust/app-cases/http/. Dates are normalized (a case must replay on another day); that reads are
# exact to the byte, dates included, is checked by tools/compare_reads.py, and the dates a write
# sets by tools/check.sh. Environment as tools/check.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
cat rust/inputs/*.jsonl > target/cases-inputs.jsonl
rust-anything app record . --http --ready "GET /health" --no-traps --ready-timeout 120 \
  --inputs target/cases-inputs.jsonl \
  --db-reset "python3 tools/db.py reset" --db-dump "python3 tools/db.py dump" \
  --normalize timestamps --normalize 'pgtime=[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?\+00' \
  "$@" -- tools/original.sh
