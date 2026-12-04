#!/usr/bin/env bash
# Records the original with rust-anything: every request of rust/inputs/*.jsonl against the plain
# Medusa, twice, with the database rows and events each one leaves (tools/db.py). The cases go to
# rust/app-cases/http/. Environment as tools/check.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
cat rust/inputs/*.jsonl > target/cases-inputs.jsonl
rust-anything app record . --http --ready "GET /health" --no-traps --ready-timeout 120 \
  --inputs target/cases-inputs.jsonl \
  --db-reset "python3 tools/db.py reset" --db-dump "python3 tools/db.py dump" \
  "$@" -- tools/original.sh
