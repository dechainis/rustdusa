#!/usr/bin/env python3
"""Compare a write scenario run against Medusa alone and against rustdusa in front of Medusa.

Reads can be checked one recorded request at a time. Writes cannot: they change the database,
generate ids and feed the next request. This runs the same scenario twice, each time from a fresh
copy of the same database:

  reference: Medusa alone, on database <prefix>_ref
  candidate: rustdusa, on database <prefix>_cand, forwarding what it does not serve to its own
             Medusa on the same database

then maps the ids each run generated (by order of first appearance), blanks timestamps written
during the run, and compares every answer and the rows each run left in the database.

Python 3 standard library only. Postgres is reached through `docker exec <container> psql`.

  tools/scenario_diff.py scenario.json \\
    --template shop_template --container shop-pg \\
    --db-url 'postgres://postgres:pw@127.0.0.1:5440/{db}' --redis-url 'redis://127.0.0.1:6390/{n}' \\
    --medusa-cmd 'medusa-launcher {port} {db_url} {redis_url}' \\
    --rust-cmd 'rustdusa-launcher {port} {db_url} {medusa_url}'

A scenario is JSON: {"headers": {...}, "steps": [{"name", "method", "path", "headers", "body",
"capture": {"var": "cart.id"}}]}. `${var}` in a path, header or body is replaced by a value
captured earlier (a dotted path into the JSON answer; `items.0.id` indexes a list).
"""

import argparse
import datetime as dt
import hashlib
import json
import os
import re
import shlex
import signal
import subprocess
import sys
import time
import urllib.error
import urllib.request

ID = re.compile(r"\b([a-z]+(?:_[a-z]+)*)_([0-9A-HJKMNP-TV-Z]{26})\b")
ISO = re.compile(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}(?::?\d{2})?)?")
# Tables Medusa writes for its own bookkeeping, compared only on request (--strict-tables).
BOOKKEEPING = {"workflow_execution", "mikro_orm_migrations", "script_migrations", "link_module_migrations"}


def psql(container, db, sql):
    out = subprocess.run(
        ["docker", "exec", "-i", container, "psql", "-U", "postgres", "-d", db, "-AtX", "-v",
         "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True, text=True)
    if out.returncode != 0:
        raise RuntimeError(f"psql {db}: {out.stderr.strip()}")
    return out.stdout


def clone(container, template, db):
    psql(container, "postgres", f'drop database if exists "{db}" with (force)')
    psql(container, "postgres", f'create database "{db}" template "{template}"')


def wait_ready(base, timeout=90):
    end = time.time() + timeout
    while time.time() < end:
        try:
            with urllib.request.urlopen(base + "/health", timeout=2) as r:
                if r.status == 200:
                    return
        except Exception:
            pass
        time.sleep(0.5)
    raise RuntimeError(f"{base} not ready after {timeout}s")


def start(cmd, log):
    return subprocess.Popen(cmd, shell=True, stdout=log, stderr=subprocess.STDOUT,
                            start_new_session=True)


def stop(proc):
    if proc and proc.poll() is None:
        os.killpg(proc.pid, signal.SIGTERM)
        try:
            proc.wait(10)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)


def subst(value, env):
    if isinstance(value, str):
        return re.sub(r"\$\{(\w+)\}", lambda m: str(env[m.group(1)]), value)
    if isinstance(value, list):
        return [subst(v, env) for v in value]
    if isinstance(value, dict):
        return {k: subst(v, env) for k, v in value.items()}
    return value


def dig(doc, path):
    for part in path.split("."):
        doc = doc[int(part)] if isinstance(doc, list) else doc[part]
    return doc


def run_steps(base, scenario):
    env, answers = {}, []
    for step in scenario["steps"]:
        headers = {**scenario.get("headers", {}), **step.get("headers", {})}
        headers = subst(headers, env)
        body = step.get("body")
        data = None
        if body is not None:
            data = json.dumps(subst(body, env)).encode()
            headers.setdefault("content-type", "application/json")
        req = urllib.request.Request(base + subst(step["path"], env), data=data,
                                     method=step.get("method", "GET"), headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                status, raw = r.status, r.read()
        except urllib.error.HTTPError as e:
            status, raw = e.code, e.read()
        try:
            doc = json.loads(raw)
        except ValueError:
            doc = raw.decode(errors="replace")
        answers.append({"step": step["name"], "status": status, "body": doc})
        for var, path in step.get("capture", {}).items():
            try:
                env[var] = dig(doc, path)
            except (KeyError, IndexError, TypeError):
                raise RuntimeError(f"step {step['name']}: no {path} in answer ({status}): {str(doc)[:300]}")
    return answers


def parse_ts(text):
    t = text.replace("Z", "+00:00").replace(" ", "T")
    m = re.match(r"(.*T\d{2}:\d{2}:\d{2})(?:\.(\d+))?(.*)$", t)
    frac = (m.group(2) or "0")[:6].ljust(6, "0")
    tz = m.group(3) or "+00:00"
    if re.fullmatch(r"[+-]\d{2}", tz):
        tz += ":00"
    return dt.datetime.fromisoformat(f"{m.group(1)}.{frac}{tz}")


class Normalizer:
    """Ids created during the run become <prefix>#n, numbered by first appearance in the answers
    (then in the changed rows); ids that already existed stay as they are. Timestamps written
    during the run become <now>."""

    def __init__(self, since, new_ids=None):
        self.since = since
        self.new_ids = new_ids  # None: every id looking generated is treated as new
        self.ids = {}

    def text(self, s):
        def id_sub(m):
            key = m.group(0)
            if self.new_ids is not None and key not in self.new_ids:
                return key
            if key not in self.ids:
                n = sum(1 for k in self.ids if k.startswith(m.group(1) + "_")) + 1
                self.ids[key] = f"{m.group(1)}#{n}"
            return self.ids[key]

        def ts_sub(m):
            try:
                return "<now>" if parse_ts(m.group(0)) >= self.since else m.group(0)
            except (ValueError, AttributeError):
                return m.group(0)

        return ISO.sub(ts_sub, ID.sub(id_sub, s))

    def value(self, v):
        if isinstance(v, str):
            return self.text(v)
        if isinstance(v, list):
            return [self.value(x) for x in v]
        if isinstance(v, dict):
            return {k: self.value(x) for k, x in v.items()}
        return v


def table_hashes(container, db):
    tables = psql(container, db, "select tablename from pg_tables where schemaname = 'public' order by 1").split()
    sql = " union all ".join(
        f"select '{t}', count(*), coalesce(md5(string_agg(md5(x::text), '' order by md5(x::text))), '') from \"{t}\" x"
        for t in tables)
    out = {}
    for line in psql(container, db, sql).splitlines():
        t, n, h = line.split("|")
        out[t] = (int(n), h)
    return out


def rows(container, db, table):
    return [json.loads(l) for l in psql(container, db, f'select row_to_json(x) from "{table}" x').splitlines() if l]


def raw_changes(container, template, template_hashes, db):
    """Per changed table: rows added or modified by the run, and rows it removed (as they were)."""
    out = {}
    for t, h in table_hashes(container, db).items():
        if template_hashes.get(t) == h:
            continue
        before = {json.dumps(r, sort_keys=True, ensure_ascii=False) for r in rows(container, template, t)}
        after = {json.dumps(r, sort_keys=True, ensure_ascii=False) for r in rows(container, db, t)}
        out[t] = (sorted(after - before), sorted(before - after))
    return out


def new_ids(changes, template_ids):
    found = set()
    for added, _ in changes.values():
        for r in added:
            found.update(m.group(0) for m in ID.finditer(r))
    return found - template_ids


def template_id_set(container, template, tables):
    ids = set()
    for t in tables:
        for r in rows(container, template, t):
            if isinstance(r.get("id"), str):
                ids.add(r["id"])
    return ids


def db_changes(changes, norm):
    """Changed rows, normalized: `+` added or modified, `-` removed. Rows are numbered for new ids
    in a stable order (sorted by their content with ids blanked) so both runs agree."""
    blank = lambda r: ID.sub("<id>", r)
    out = {}
    for t in sorted(changes):
        added, removed = changes[t]
        for r in sorted(added, key=blank):
            norm.text(r)  # number this table's new ids in a run-independent order
        out[t] = sorted(["+ " + json.dumps(norm.value(json.loads(r)), sort_keys=True, ensure_ascii=False) for r in added]
                        + ["- " + norm.text(r) for r in removed])
    return out


def first_diff(a, b, path="$"):
    if type(a) is not type(b):
        return f"{path}: {json.dumps(a)[:120]} != {json.dumps(b)[:120]}"
    if isinstance(a, dict):
        if list(a) != list(b):
            return f"{path}: keys {list(a)} != {list(b)}"
        for k in a:
            d = first_diff(a[k], b[k], f"{path}.{k}")
            if d:
                return d
        return None
    if isinstance(a, list):
        if len(a) != len(b):
            return f"{path}: {len(a)} items != {len(b)}"
        for i, (x, y) in enumerate(zip(a, b)):
            d = first_diff(x, y, f"{path}[{i}]")
            if d:
                return d
        return None
    return None if a == b else f"{path}: {json.dumps(a)[:120]} != {json.dumps(b)[:120]}"


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("scenario")
    ap.add_argument("--template", required=True, help="database both runs are copied from")
    ap.add_argument("--container", required=True, help="Postgres docker container")
    ap.add_argument("--db-url", required=True, help="Postgres URL with {db}")
    ap.add_argument("--redis-url", required=True, help="Redis URL with {n}, a database number per server")
    ap.add_argument("--medusa-cmd", required=True, help="starts Medusa: {port} {db_url} {redis_url}")
    ap.add_argument("--rust-cmd", required=True, help="starts rustdusa: {port} {db_url} {medusa_url}")
    ap.add_argument("--prefix", default="sdiff")
    ap.add_argument("--ports", default="9301,9302,9303")
    ap.add_argument("--logs", default=".")
    ap.add_argument("--strict-tables", action="store_true", help="also compare Medusa's bookkeeping tables")
    ap.add_argument("--plant-sql", help="self-test: SQL run on the candidate database after its steps; "
                    "the comparison must then fail")
    a = ap.parse_args()

    scenario = json.load(open(a.scenario))
    p_ref, p_med, p_rust = a.ports.split(",")
    db_ref, db_cand = f"{a.prefix}_ref", f"{a.prefix}_cand"
    template_hashes = table_hashes(a.container, a.template)
    results, procs = {}, []
    try:
        for side, db in (("reference", db_ref), ("candidate", db_cand)):
            # Anything written from here on, servers starting up included, is this run's.
            since = dt.datetime.now(dt.timezone.utc) - dt.timedelta(seconds=1)
            clone(a.container, a.template, db)
            url = a.db_url.format(db=db)
            log = open(os.path.join(a.logs, f"{a.prefix}-{side}.log"), "w")
            if side == "reference":
                procs.append(start(a.medusa_cmd.format(port=p_ref, db_url=shlex.quote(url),
                                                       redis_url=shlex.quote(a.redis_url.format(n=1))), log))
                base = f"http://127.0.0.1:{p_ref}"
                wait_ready(base)
            else:
                procs.append(start(a.medusa_cmd.format(port=p_med, db_url=shlex.quote(url),
                                                       redis_url=shlex.quote(a.redis_url.format(n=2))), log))
                wait_ready(f"http://127.0.0.1:{p_med}")
                procs.append(start(a.rust_cmd.format(port=p_rust, db_url=shlex.quote(url),
                                                     medusa_url=shlex.quote(f"http://127.0.0.1:{p_med}")), log))
                base = f"http://127.0.0.1:{p_rust}"
                wait_ready(base, 30)
            answers = run_steps(base, scenario)
            time.sleep(scenario.get("settle_seconds", 2))  # subscribers and async work
            if side == "candidate" and a.plant_sql:
                psql(a.container, db, a.plant_sql)
            changes = raw_changes(a.container, a.template, template_hashes, db)
            created = new_ids(changes, template_id_set(a.container, a.template, changes))
            norm = Normalizer(since, created)
            results[side] = (norm.value(answers), db_changes(changes, norm))
            for p in procs:
                stop(p)
            procs = []
    finally:
        for p in procs:
            stop(p)

    (ans_r, db_r), (ans_c, db_c) = results["reference"], results["candidate"]
    failures = 0
    for r, c in zip(ans_r, ans_c):
        d = first_diff(r, c)
        print(f"{'ok  ' if not d else 'DIFF'} {r['step']}: {r['status']}" + (f"\n     {d}" if d else ""))
        failures += bool(d)
    for t in sorted(set(db_r) | set(db_c)):
        same = db_r.get(t) == db_c.get(t)
        note = " (bookkeeping, not compared)" if t in BOOKKEEPING and not a.strict_tables else ""
        if note:
            same = True
        rows_r, rows_c = db_r.get(t, []), db_c.get(t, [])
        print(f"{'ok  ' if same else 'DIFF'} table {t}: {len(rows_r)} changed rows / {len(rows_c)}{note}")
        if not same:
            failures += 1
            only_r = sorted(set(rows_r) - set(rows_c))[:2]
            only_c = sorted(set(rows_c) - set(rows_r))[:2]
            for x in only_r:
                print(f"     reference only: {x[:300]}")
            for x in only_c:
                print(f"     candidate only: {x[:300]}")
    print(f"\n{len(ans_r)} steps, {len(set(db_r) | set(db_c))} tables changed: "
          + ("same answers and same database" if not failures else f"{failures} differences"))
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
