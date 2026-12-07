#!/usr/bin/env bash
# Records the original with rust-anything: every request of rust/inputs/*.jsonl against the plain
# Medusa, twice, with the database rows and events each one leaves (tools/db.py). The cases go to
# rust/app-cases/http/. Dates are normalized (a case must replay on another day); that reads are
# exact to the byte, dates included, is checked by tools/compare_reads.py, and the dates a write
# sets by tools/check.sh. Environment as tools/check.sh.
# `nodemodules`: Medusa stores each workflow's file in `workflow_execution` (`metadata.sourcePath`,
# `getCallerFilePath()`) as an absolute path of this machine's node_modules, which the workflow
# execution routes answer: the directory up to `node_modules/` is a wildcard on both sides, so no
# local path goes into a case and Rust and Medusa compare alike on any machine.
set -euo pipefail
cd "$(dirname "$0")/.."
cat rust/inputs/*.jsonl > target/cases-inputs.jsonl
rust-anything app record . --http --ready "GET /health" --no-traps --ready-timeout 120 \
  --inputs target/cases-inputs.jsonl \
  --db-reset "python3 tools/db.py reset" --db-dump "python3 tools/db.py dump" \
  --normalize timestamps --normalize 'pgtime=[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?\+00' \
  --normalize 'nodemodules=/[^"\n]*/node_modules/' \
  "$@" -- tools/original.sh
