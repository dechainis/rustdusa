#!/usr/bin/env bash
# Starts rustdusa for the checker: rust-server.sh PORT DATABASE_URL MEDUSA_URL REDIS_URL [FALLBACK_LOG]
set -euo pipefail
export PORT=$1 DATABASE_URL=$2 MEDUSA_URL=$3 REDIS_URL=$4 RUST_ANYTHING_FALLBACK_LOG=${5:-}
export RUSTDUSA_MARK=${RUSTDUSA_MARK:-1}
# Medusa's configuration as reference/src/scripts/dump-config.ts wrote it for reference/.
export RUSTDUSA_MEDUSA_CONFIG=${RUSTDUSA_MEDUSA_CONFIG:-$(cd "$(dirname "$0")/.." && pwd)/rust/app/medusa-config.json}
# The reference Medusa's local file provider writes under its working directory's `static`.
export RUSTDUSA_FILE_DIR=${RUSTDUSA_FILE_DIR:-"$(cd "$(dirname "$0")/.." && pwd)/reference/static"}
export JWT_SECRET=${JWT_SECRET:-supersecret} COOKIE_SECRET=${COOKIE_SECRET:-supersecret}
exec "$(dirname "$0")/../target/release/rustdusa-server"
