#!/usr/bin/env bash
# Rebuilds rust/fixtures/medusa_plain.sql from nothing: a migrated database, the starter's seed,
# seed-extra.ts, the admin user (`medusa user`), the rows tools/fixture_steps.py adds through Medusa's own API, then seed-taxes.ts.
# Every id changes, so afterwards: tools/db.py load, tools/make_inputs.py, tools/record.sh.
#
#   tools/make-fixture.sh                # from nothing
#   tools/make-fixture.sh --taxes-only   # the committed fixture plus seed-taxes.ts: the ids
#                                        # already there stay (how the tax rows were added)
# Environment as tools/check.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
PG=${RUSTDUSA_PG_CONTAINER:-rustdusa-pg}
DEFAULT_PG_URL='postgres://postgres:postgres@127.0.0.1:5432/{db}'
DEFAULT_REDIS_URL='redis://127.0.0.1:6379/{n}'
PG_URL=${RUSTDUSA_PG_URL:-$DEFAULT_PG_URL}
REDIS_URL=${RUSTDUSA_REDIS_URL:-$DEFAULT_REDIS_URL}
DB=rustdusa_build${RUSTDUSA_SLOT:-}
# Medusa stores each workflow's file in `workflow_execution` (`metadata.sourcePath`) as an absolute
# path of this machine's node_modules: the fixture keeps it relative to the repository instead,
# the same on every machine (Medusa only shows it in the workflow execution routes).
neutral() { sed -E 's#"sourcePath": "[^"]*/node_modules/#"sourcePath": "reference/node_modules/#g'; }
export DATABASE_URL=${PG_URL/\{db\}/$DB}
docker exec "$PG" psql -U postgres -c "drop database if exists $DB with (force)" -c "create database $DB"
if [ "${1:-}" = "--taxes-only" ]; then
  docker exec -i "$PG" psql -U postgres -d "$DB" -q -v ON_ERROR_STOP=1 < rust/fixtures/medusa_plain.sql > /dev/null
  (cd reference && node_modules/.bin/medusa exec ./src/scripts/seed-taxes.ts)
  docker exec "$PG" pg_dump -U postgres --no-owner --no-privileges "$DB" | neutral > rust/fixtures/medusa_plain.sql
  echo "wrote rust/fixtures/medusa_plain.sql"
  exit 0
fi
(cd reference && node_modules/.bin/medusa db:migrate && node_modules/.bin/medusa exec ./src/scripts/seed.ts \
  && node_modules/.bin/medusa exec ./src/scripts/seed-extra.ts \
  && node_modules/.bin/medusa user -e admin@example.com -p 'admin password 1')
tools/ref-medusa.sh 9390 "$DATABASE_URL" "${REDIS_URL/\{n\}/4}" &
MEDUSA=$!
trap 'kill $MEDUSA 2>/dev/null || true' EXIT
for _ in $(seq 1 120); do curl -sf http://127.0.0.1:9390/health > /dev/null && break; sleep 0.5; done
KEY=$(docker exec "$PG" psql -U postgres -d "$DB" -Atc "select token from api_key where type = 'publishable' limit 1")
python3 tools/fixture_steps.py http://127.0.0.1:9390 "$KEY"
kill $MEDUSA; wait $MEDUSA 2>/dev/null || true
(cd reference && node_modules/.bin/medusa exec ./src/scripts/seed-taxes.ts)
docker exec "$PG" pg_dump -U postgres --no-owner --no-privileges "$DB" | neutral > rust/fixtures/medusa_plain.sql
echo "wrote rust/fixtures/medusa_plain.sql"
