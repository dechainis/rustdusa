#!/usr/bin/env bash
# Runs the reference Medusa's migrations (reference/) on a database: ref-migrate.sh DATABASE_URL
# With MEDUSA_RBAC=true (medusa-config.ts) the RBAC module's tables and migration scripts too.
set -euo pipefail
cd "$(dirname "$0")/../reference"
export DATABASE_URL=$1
export JWT_SECRET=${JWT_SECRET:-supersecret} COOKIE_SECRET=${COOKIE_SECRET:-supersecret}
exec node_modules/.bin/medusa db:migrate
