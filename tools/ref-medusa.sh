#!/usr/bin/env bash
# Starts the plain reference Medusa (reference/): ref-medusa.sh PORT DATABASE_URL REDIS_URL [EVENT_LOG]
set -euo pipefail
cd "$(dirname "$0")/../reference"
export PORT=$1 DATABASE_URL=$2 REDIS_URL=$3 EVENT_LOG=${4:-}
export JWT_SECRET=${JWT_SECRET:-supersecret} COOKIE_SECRET=${COOKIE_SECRET:-supersecret}
exec node_modules/.bin/medusa start
