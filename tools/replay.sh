#!/usr/bin/env bash
# Replays the recorded cases against rustdusa in front of Medusa (rust-anything app replay) and
# prints the pass and fallback rates. `--case <name>` reruns one. Environment as tools/check.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release -q
rust-anything app replay . --build tools/front-door.sh "$@"
