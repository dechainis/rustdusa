#!/usr/bin/env bash
# The migration's final measure (ADR-014, ADR-023): what rustdusa answers with no Medusa at all.
#
#   tools/no-node-check.sh                      # every recorded case, then every scenario
#   tools/no-node-check.sh --replay-only [--case <name>]   # other arguments go to `app replay`
#   tools/no-node-check.sh --scenarios-only [scenarios/x.json ...]
#
# 1. Replays every recorded case (rust/app-cases) against tools/no-node-door.sh: rustdusa alone,
#    forwarding to a port where nothing listens, its own worker writing the event log. A case
#    passes only if rustdusa answers it exactly as Medusa did, rows and events included.
# 2. Runs the scenarios as tools/check.sh does, the reference side still plain Medusa, the
#    candidate side rustdusa without Medusa (`tools/scenario_diff.py --no-node`).
# 3. tools/no_node_report.py writes rust/no-node.md: N of M cases and steps, and what fails,
#    grouped by endpoint (forwarded by rustdusa, or answered but different, usually because an
#    earlier write needed Medusa).
#
# Outputs under target/no-node (RUSTDUSA_NO_NODE_OUT). Environment as tools/check.sh. A failing
# case is the expected result until the port is complete: the script exits 0 when it could run.
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=${RUSTDUSA_NO_NODE_OUT:-target/no-node}
replay=1
scenarios=1
case "${1:-}" in
  --replay-only) scenarios=0; shift ;;
  --scenarios-only) replay=0; shift ;;
esac
mkdir -p "$OUT/scenarios"
cargo build --release -q
if [ $replay = 1 ]; then
  echo "== replay without Node"
  replay_args=()
  if [ $scenarios = 0 ]; then replay_args=("$@"); fi
  rust-anything app replay . --build tools/no-node-door.sh --json ${replay_args[@]+"${replay_args[@]}"} \
    > "$OUT/replay.json" || true
  # The replay writes its report into the cases; keep it here and leave the committed one.
  cp rust/app-cases/replay-report.md "$OUT/replay-report.md"
  git checkout -- rust/app-cases/replay-report.md 2> /dev/null || true
fi
if [ $scenarios = 1 ]; then
  echo "== scenarios without Node"
  rm -f "$OUT"/scenarios/*.json
  CHECK_ARGS="--no-node --results-dir $OUT/scenarios ${CHECK_ARGS:-}" RUSTDUSA_LOGS="$OUT/logs" \
    tools/check.sh "$@" > "$OUT/scenarios.log" 2>&1 || true
fi
python3 tools/no_node_report.py "$OUT" rust/no-node.md
