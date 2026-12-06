#!/usr/bin/env python3
"""The database of the recorded cases, for `rust-anything app record --db-reset/--db-dump`.

  tools/db.py load           # (re)build the template database from rust/fixtures/medusa_plain.sql
  tools/db.py reset [db]     # a fresh copy of the template; empties the event log
  tools/db.py dump [db]      # what changed since the reset: rows added (+) and removed (-),
                             # per table, and the events published

Postgres runs in a docker container (RUSTDUSA_PG_CONTAINER, default rustdusa-pg). The dump is
what a recorded case stores next to each answer: a build that answers the same but writes other
rows, or publishes other events, fails the replay.
"""
import os
import base64
import json
import re
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PG = os.environ.get("RUSTDUSA_PG_CONTAINER", "rustdusa-pg")
TEMPLATE = os.environ.get("RUSTDUSA_TEMPLATE", "rustdusa_fixture")
STATE = os.path.join(ROOT, "target", "cases")
EVENTS = os.path.join(STATE, "events.jsonl")
# Reference data no route writes, and Medusa's own bookkeeping.
SKIP = {"currency", "region_country", "mikro_orm_migrations", "script_migrations",
        "link_module_migrations", "workflow_execution"}


def psql(db, sql, stdin=None):
    out = subprocess.run(["docker", "exec", "-i", PG, "psql", "-U", "postgres", "-d", db, "-AtqX",
                          "-v", "ON_ERROR_STOP=1"] + (["-c", sql] if sql else []),
                         input=stdin, capture_output=True, text=True)
    if out.returncode != 0:
        sys.exit(f"psql {db}: {out.stderr.strip()[:500]}")
    return out.stdout


def load():
    psql("postgres", f'drop database if exists "{TEMPLATE}" with (force)')
    psql("postgres", f'create database "{TEMPLATE}"')
    psql(TEMPLATE, None, stdin=open(os.path.join(ROOT, "rust/fixtures/medusa_plain.sql")).read())


def snapshot(db):
    """Every row of every table that can change, as `table<TAB>row` lines."""
    tables = [t for t in psql(db, "select tablename from pg_tables where schemaname = 'public' order by 1").split()
              if t not in SKIP]
    sql = " union all ".join(f"select '{t}' as t, x::text as r from \"{t}\" x" for t in tables)
    return sorted(psql(db, f"select t || E'\\t' || r from ({sql}) s").splitlines())


def reset(db):
    if TEMPLATE not in psql("postgres", "select datname from pg_database").split():
        load()
    psql("postgres", f'drop database if exists "{db}" with (force)')
    psql("postgres", f'create database "{db}" template "{TEMPLATE}"')
    os.makedirs(STATE, exist_ok=True)
    open(os.path.join(STATE, f"{db}.baseline"), "w").write("\n".join(snapshot(db)) + "\n")
    open(EVENTS, "w").close()
    if os.environ.get("RUSTDUSA_DB_DEBUG"):
        with open(os.path.join(STATE, "dump-debug.log"), "a") as f:
            f.write(f"{time.time():.3f} reset\n")


def dump(db):
    # Subscribers run after the answer: wait until the event log stops growing.
    size, quiet = -1, 0
    for _ in range(40):
        now = os.path.getsize(EVENTS) if os.path.exists(EVENTS) else 0
        quiet = quiet + 1 if now == size else 0
        if quiet >= 3:
            break
        size = now
        time.sleep(0.05)
    before = set(open(os.path.join(STATE, f"{db}.baseline")).read().splitlines())
    after = set(snapshot(db))
    if os.environ.get("RUSTDUSA_DB_DEBUG"):
        with open(os.path.join(STATE, "dump-debug.log"), "a") as f:
            f.write(f"{time.time():.3f} +{len(after - before)} -{len(before - after)}\n")
    known = {m.group(0) for line in before for m in ULID_ID.finditer(line)}
    for line in sorted(after - before, key=lambda l: stable_order(l, known)):
        print("+ " + line)
    for line in sorted(before - after, key=lambda l: stable_order(l, known)):
        print("- " + line)
    if os.path.exists(EVENTS):
        for line in sorted(stable_jwts(l) for l in open(EVENTS).read().splitlines()):
            print("event " + line)


ULID_ID = re.compile(r"\b[a-z]+_[0-9A-HJKMNP-TV-Z]{26}\b")


def stable_order(line, known=frozenset()):
    """Rows are listed by their content first, their new ids last: two rows made in one millisecond
    get ULIDs whose order differs between runs, and the recorder masks those ids, so ordering by them
    would put the same rows in another order on every run (and every later case's effects with
    them). Ids the baseline already holds (`known`: the fixture's) are the same on every run, so they
    stay in the content: two rule values told apart only by the fixture tag they name sort by it."""
    return (ULID_ID.sub(lambda m: m.group(0) if m.group(0) in known else "~", line), line)


JWT = re.compile(r'"(eyJ[A-Za-z0-9_-]+)\.([A-Za-z0-9_-]+)\.[A-Za-z0-9_-]+"')


def stable_jwts(line):
    """A token in an event (a password reset's) carries a random `jti` and the time: it is written
    as its other claims, so cases compare what the token says and sort the same every run. The
    scenarios keep the whole token (they log in with it)."""
    def claims(m):
        payload = m.group(2) + "=" * (-len(m.group(2)) % 4)
        try:
            data = json.loads(base64.urlsafe_b64decode(payload))
        except ValueError:
            return m.group(0)
        kept = {k: v for k, v in sorted(data.items()) if k not in ("jti", "iat", "exp")}
        return json.dumps("<jwt " + json.dumps(kept, separators=(",", ":")) + ">")
    return JWT.sub(claims, line)


if __name__ == "__main__":
    command = sys.argv[1] if len(sys.argv) > 1 else ""
    db = sys.argv[2] if len(sys.argv) > 2 else "rustdusa_cases" + os.environ.get("RUSTDUSA_SLOT", "")
    {"load": load, "reset": lambda: reset(db), "dump": lambda: dump(db)}.get(command, lambda: sys.exit(__doc__))()
