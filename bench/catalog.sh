#!/usr/bin/env bash
# Load test for a Store API catalog route, sampling the server's memory and CPU.
# Usage: PK=<publishable key> bench/catalog.sh <base-url> <server-pid> [seconds] [connections] [path]
set -euo pipefail

BASE=${1:?base url, e.g. http://127.0.0.1:9000}
PID=${2:?pid of the server process}
SECS=${3:-30}
CONN=${4:-20}
: "${PK:?set PK to a publishable API key}"
URL="$BASE${5:-/store/products?limit=12&fields=id,title,handle,thumbnail}"
OUT=$(mktemp -d)

command -v oha >/dev/null || { echo "needs oha: cargo install oha" >&2; exit 1; }

printf 'idle: '; ps -o rss= -p "$PID" | awk '{printf "%.0f MB RSS\n", $1/1024}'
oha -n 200 -c 10 --no-tui -H "x-publishable-api-key: $PK" "$URL" >/dev/null

( while kill -0 "$PID" 2>/dev/null; do ps -o rss=,%cpu= -p "$PID"; sleep 0.5; done > "$OUT/samples" ) &
SAMPLER=$!
oha -z "${SECS}s" -c "$CONN" --no-tui -H "x-publishable-api-key: $PK" "$URL" > "$OUT/oha.txt"
kill "$SAMPLER" 2>/dev/null; wait "$SAMPLER" 2>/dev/null || true

grep -E 'Requests/sec|50.00%|99.00%|Slowest|\[[0-9]{3}\]' "$OUT/oha.txt"
awk '{ if ($1 > m) m = $1; c += $2; n++; if ($2 > mc) mc = $2 }
     END { printf "RSS peak: %.0f MB | CPU avg: %.0f%% | CPU peak: %.0f%%\n", m/1024, c/n, mc }' "$OUT/samples"
echo "raw output: $OUT"
