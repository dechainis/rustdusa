#!/usr/bin/env python3
"""Compare a scenario run against Medusa alone and against rustdusa in front of Medusa.

Reads can be checked one recorded request at a time. Writes cannot: they change the database,
generate ids and feed the next request. This runs the same scenario twice, each time from a fresh
copy of the same database:

  reference: Medusa alone, on database <prefix>_ref
  candidate: rustdusa, on database <prefix>_cand, forwarding what it does not serve to its own
             Medusa on the same database

then maps the ids each run generated (by order of first appearance), blanks timestamps written
during the run, opens JWTs, and compares every answer, the rows each run added, changed or
removed, and the events each run published.

Python 3.9+ standard library only. Postgres is reached through `docker exec <container> psql`.
`tools/check.sh` wraps this with the local defaults.

A scenario is JSON:

  {"headers": {...}, "settle_seconds": 2, "opaque_columns": ["table.column.path"],
   "steps": [{"name", "method", "path", "headers", "body", "capture": {"var": "cart.id"},
              "direct": false, "capture_event": {"var": "event.name:data.token"}}]}

`${var}` in a path, header or body is replaced by a `--var`, a `--var-sql` or a value captured
from an earlier answer (a dotted path into the JSON; `items.0.id` indexes a list);
`${totp:var}` is the current TOTP code of a captured base32 secret (an MFA factor's). A step with
`"direct": true` goes straight to the candidate's Medusa, bypassing rustdusa: it checks that
Medusa accepts what rustdusa wrote (a token, a password hash). `opaque_columns` names values
that are random on both sides (a salted hash): only their presence is compared.
`opaque_patterns` are regular expressions for random values that also travel in answers and
events (an API key's token, shown once): every match becomes `<opaque N>`, N the pattern's
position, wherever it appears.

A step's `"multipart": [{"name", "filename", "content_type", "content"}]` sends a
`multipart/form-data` body instead of JSON (a file upload). `"compare_files": {"dir", "pattern"}`
also compares the files each run wrote in that directory (names matching the regular expression),
normalized like the answers; Medusa's local file provider names files with `Date.now()`, which an
`opaque_patterns` entry blanks.

A capture path `header:<name>` takes a response header up to its first `;` (a cookie to send
back). `capture_event` waits for the last event of that name in the run's event log and takes a
path into it (a password reset token travels only in its event). A `set-cookie` header named in
`compare_headers` is compared with the session id, its signature and a future expiry date blanked;
a JWT's `jti` is random on both sides and compared only as present.

A path outside printable ASCII (a handle with an accent) is sent percent-encoded as UTF-8.
`--no-node` runs the candidate without any Medusa (ADR-014): rustdusa forwards to a port where
nothing listens and its own worker (`RUSTDUSA_WORKER=on`) writes the event log; a step that cannot
run there is answered `skipped` instead of stopping the scenario. `--results-dir` also writes the
comparison per step, table and event log as JSON (`tools/no-node-check.sh` reads it).
"""

import argparse
import base64
import datetime as dt
import hashlib
import hmac
import json
import os
import re
import shlex
import signal
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

# Medusa's ids: a ULID, usually after a prefix (`cart_01...`); a few tables use the bare ULID.
ID = re.compile(r"\b(?:([a-z]+(?:_[a-z]+)*)_)?([0-9A-HJKMNP-TV-Z]{26})\b")
ISO = re.compile(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}(?::?\d{2})?)?")
JWT = re.compile(r"\beyJ[A-Za-z0-9_-]+\.eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+")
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


# Variables a scenario may set on both Medusas (`"medusa_env"`): feature flags, and modules the
# reference's medusa-config.ts installs on request. A module needs its tables: a scenario naming
# one of MIGRATED runs on a copy of the template migrated with it (see derived_template).
MEDUSA_ENV = re.compile(r"MEDUSA_FF_[A-Z0-9_]+|MEDUSA_RBAC|AUTH_MFA_ENCRYPTION_KEY")
MIGRATED = ("MEDUSA_RBAC",)


def derived_template(a, menv_vars):
    """The template a scenario runs on: --template itself, or, when the scenario installs a module
    (MIGRATED), `<template>_<module>_<prefix>`: a copy of --template on which `--migrate-cmd` ran
    `medusa db:migrate` with the module on (its tables, and its migration scripts: the RBAC one
    gives every existing user the Super Admin role). Rebuilt when --template changed since."""
    wanted = [k for k in MIGRATED if k in menv_vars]
    if not wanted:
        return a.template
    if not a.migrate_cmd:
        raise RuntimeError(f"{', '.join(wanted)} needs --migrate-cmd")
    # One per --prefix (per slot): two checkouts never rebuild the same database at once.
    name = "_".join([a.template] + [k.split("_", 1)[1].lower() for k in wanted] + [a.prefix])
    source = json.dumps(sorted(table_hashes(a.container, a.template).items()))
    stamp = hashlib.md5(source.encode()).hexdigest()
    current = psql(a.container, "postgres",
                   f"select shobj_description(oid, 'pg_database') from pg_database where datname = '{name}'").strip()
    if current == stamp:
        return name
    clone(a.container, a.template, name)
    env = "".join(f"{k}={shlex.quote(str(menv_vars[k]))} " for k in wanted)
    url = shlex.quote(a.db_url.format(db=name))
    with open(os.path.join(a.logs, f"{name}-migrate.log"), "w") as log:
        if subprocess.run(env + a.migrate_cmd.format(db_url=url), shell=True, stdout=log,
                          stderr=subprocess.STDOUT).returncode != 0:
            raise RuntimeError(f"migrating {name} failed: see {log.name}")
    psql(a.container, "postgres", f"comment on database \"{name}\" is '{stamp}'")
    return name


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


def totp(secret, at=None):
    """The RFC 6238 code (SHA-1, 6 digits, 30 s) of a base32 secret now: `${totp:var}` in a step
    sends the current code of the TOTP secret an earlier step captured (each side its own)."""
    key = base64.b32decode(secret + "=" * (-len(secret) % 8))
    counter = int((time.time() if at is None else at) // 30)
    digest = hmac.new(key, counter.to_bytes(8, "big"), hashlib.sha1).digest()
    offset = digest[-1] & 15
    return f"{(int.from_bytes(digest[offset:offset + 4], 'big') & 0x7FFFFFFF) % 1000000:06d}"


def subst(value, env):
    if isinstance(value, str):
        value = re.sub(r"\$\{totp:(\w+)\}", lambda m: totp(env[m.group(1)]), value)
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


SET_COOKIE_SID = re.compile(r"=s%3A[A-Za-z0-9_-]+\.[A-Za-z0-9%]+;")
COOKIE_DATE = re.compile(r"Expires=([A-Z][a-z]{2}, \d{2} [A-Z][a-z]{2} \d{4} \d{2}:\d{2}:\d{2} GMT)")


def cookie_header(value):
    """A Set-Cookie header with what is random per run blanked: the signed session id, and an
    expiry date in the future (the clearing date of 1970 is kept)."""
    if value is None:
        return None
    value = SET_COOKIE_SID.sub("=s%3A<sid>.<signature>;", value)

    def date(m):
        when = dt.datetime.strptime(m.group(1), "%a, %d %b %Y %H:%M:%S GMT").replace(tzinfo=dt.timezone.utc)
        return "Expires=<future>" if when > dt.datetime.now(dt.timezone.utc) else m.group(0)
    return COOKIE_DATE.sub(date, value)


def logged_events(events_log, name):
    if not events_log or not os.path.exists(events_log):
        return []
    found = (json.loads(l) for l in open(events_log).read().splitlines() if l)
    return [e for e in found if e.get("name") == name]


def wait_event(events_log, name, path, seen, timeout=15):
    """The first event of that name logged after the `seen` ones (those before the step)."""
    end = time.time() + timeout
    while time.time() < end:
        found = logged_events(events_log, name)
        if len(found) > seen:
            return dig(found[seen], path)
        time.sleep(0.3)
    raise RuntimeError(f"no event {name} in {events_log} after {timeout}s")


MULTIPART_BOUNDARY = "rustdusa-scenario-boundary"


def multipart_body(parts):
    """A `multipart/form-data` body from `[{"name", "filename", "content_type", "content"}]`."""
    out = b""
    for p in parts:
        disposition = f'form-data; name="{p["name"]}"'
        if "filename" in p:
            disposition += f'; filename="{p["filename"]}"'
        out += f"--{MULTIPART_BOUNDARY}\r\nContent-Disposition: {disposition}\r\n".encode()
        if "content_type" in p:
            out += f"Content-Type: {p['content_type']}\r\n".encode()
        out += b"\r\n" + p.get("content", "").encode() + b"\r\n"
    out += f"--{MULTIPART_BOUNDARY}--\r\n".encode()
    return out, f"multipart/form-data; boundary={MULTIPART_BOUNDARY}"


def files_in(spec):
    """The files of a scenario's `compare_files` directory whose names match its pattern."""
    if not spec or not os.path.isdir(spec["dir"]):
        return set()
    return {f for f in os.listdir(spec["dir"]) if re.fullmatch(spec["pattern"], f)}


def new_files(spec, before, norm):
    """The files a run wrote (`compare_files`), as normalized `name: content` lines, removed
    afterwards so the next run starts from the same directory."""
    out = []
    for f in sorted(files_in(spec) - before):
        path = os.path.join(spec["dir"], f)
        with open(path, encoding="utf-8", errors="replace") as fh:
            content = fh.read()
        os.remove(path)
        out.append(norm.text(f) + ": " + norm.text(content))
    return sorted(out)


# Characters a request target may carry as they are: printable ASCII. Anything else (a handle
# with an accent, a space) is percent-encoded as UTF-8, as a browser or curl sends it;
# `http.client` refuses a target that is not ASCII.
URL_SAFE = "".join(chr(c) for c in range(0x21, 0x7F))


def request_target(path):
    return urllib.parse.quote(path, safe=URL_SAFE)


def run_steps(base, direct_base, scenario, variables, events_log=None, marks=None, lenient=False):
    """Runs the steps; `marks` gets, per step, its name and how many lines the event log held when
    it started (to say after which step an event was logged). `lenient` (the run without Node of
    tools/no-node-check.sh) goes on past a step that cannot run: a server that refuses the
    connection answers status 0, a capture that fails leaves its variable unset, and a step that
    needs an unset variable is answered `skipped`."""
    env, answers = dict(variables), []
    for step in scenario["steps"]:
        if not lenient:
            answers.append(run_step(step, base, direct_base, scenario, env, events_log, marks))
            continue
        try:
            answers.append(run_step(step, base, direct_base, scenario, env, events_log, marks, True))
        except (KeyError, RuntimeError) as e:
            answers.append({"step": step["name"], "status": "skipped", "body": f"skipped: {e}",
                            "_served": False})
    return answers


def run_step(step, base, direct_base, scenario, env, events_log, marks, lenient=False):
    if marks is not None:
        logged = len(open(events_log).read().splitlines()) if events_log and os.path.exists(events_log) else 0
        marks.append((step["name"], logged))
    headers = {**scenario.get("headers", {}), **step.get("headers", {})}
    headers = {k: v for k, v in subst(headers, env).items() if v is not None}
    body = step.get("body")
    data = None
    if body is not None:
        data = json.dumps(subst(body, env)).encode()
        headers.setdefault("content-type", "application/json")
    if step.get("multipart") is not None:
        data, headers["content-type"] = multipart_body(subst(step["multipart"], env))
    target = direct_base if step.get("direct") else base
    seen = {spec: len(logged_events(events_log, spec.split(":", 1)[0]))
            for spec in step.get("capture_event", {}).values()}
    req = urllib.request.Request(target + request_target(subst(step["path"], env)), data=data,
                                 method=step.get("method", "GET"), headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            status, raw, got = r.status, r.read(), r.headers
    except urllib.error.HTTPError as e:
        status, raw, got = e.code, e.read(), e.headers
    except urllib.error.URLError as e:
        if not lenient:
            raise
        # The run without Node: a `direct` step to the Medusa that is not there.
        status, raw, got = 0, f"connection failed: {e.reason}".encode(), {}
    try:
        doc = json.loads(raw)
    except ValueError:
        doc = raw.decode(errors="replace")
    answer = {"step": step["name"], "status": status, "body": doc,
              "_served": got.get("x-rustdusa-served") == "1"}
    for h in step.get("compare_headers", scenario.get("compare_headers", [])):
        value = got.get(h)
        answer.setdefault("headers", {})[h] = cookie_header(value) if h.lower() == "set-cookie" else value
    try:
        for var, path in step.get("capture", {}).items():
            if path.startswith("header:"):
                value = got.get(path[len("header:"):])
                if value is None:
                    raise RuntimeError(f"step {step['name']}: no {path} in answer ({status})")
                env[var] = value.split(";")[0]
                continue
            try:
                env[var] = dig(doc, path)
            except (KeyError, IndexError, TypeError):
                raise RuntimeError(f"step {step['name']}: no {path} in answer ({status}): {str(doc)[:300]}")
        for var, spec in step.get("capture_event", {}).items():
            name, path = spec.split(":", 1)
            env[var] = wait_event(events_log, name, path, seen[spec], timeout=5 if lenient else 15)
    except RuntimeError:
        if not lenient:
            raise
    return answer


def parse_ts(text):
    t = text.replace("Z", "+00:00").replace(" ", "T")
    m = re.match(r"(.*T\d{2}:\d{2}:\d{2})(?:\.(\d+))?(.*)$", t)
    frac = (m.group(2) or "0")[:6].ljust(6, "0")
    tz = m.group(3) or "+00:00"
    if re.fullmatch(r"[+-]\d{2}", tz):
        tz += ":00"
    return dt.datetime.fromisoformat(f"{m.group(1)}.{frac}{tz}")


def b64url(part):
    return base64.urlsafe_b64decode(part + "=" * (-len(part) % 4))


class Normalizer:
    """Ids created during the run become <prefix>#n, numbered by first appearance in the answers
    (then in the changed rows); ids that already existed stay as they are. Timestamps written
    during the run become <now>. A JWT becomes its header and claims, with `iat` checked to be
    from the run and `exp` written as its distance from `iat`."""

    def __init__(self, since, new_ids=None, opaque=()):
        self.since = since
        self.new_ids = new_ids  # None: every id looking generated is treated as new
        self.ids = {}
        self.opaque = [re.compile(p) for p in opaque]

    def _generated_during_run(self, ulid):
        """A ULID's first ten characters are its creation time in milliseconds: an id written
        and deleted during the run (a replaced payment session) is in no changed row, but its
        time says it is new."""
        ms = 0
        for c in ulid[:10]:
            ms = ms * 32 + "0123456789ABCDEFGHJKMNPQRSTVWXYZ".index(c)
        return ms >= self.since.timestamp() * 1000

    def _id(self, m):
        key = m.group(0)
        if self.new_ids is not None and key not in self.new_ids \
                and not self._generated_during_run(m.group(2)):
            return key
        if key not in self.ids:
            prefix = m.group(1) or "ulid"
            n = sum(1 for v in self.ids.values() if v.startswith(prefix + "#")) + 1
            self.ids[key] = f"{prefix}#{n}"
        return self.ids[key]

    def _ts(self, m):
        try:
            return "<now>" if parse_ts(m.group(0)) >= self.since else m.group(0)
        except (ValueError, AttributeError):
            return m.group(0)

    def _jwt(self, m):
        try:
            header, claims, _ = m.group(0).split(".")
            header, claims = json.loads(b64url(header)), json.loads(b64url(claims))
        except ValueError:
            return m.group(0)
        iat = claims.get("iat")
        if isinstance(iat, (int, float)):
            if isinstance(claims.get("exp"), (int, float)):
                claims["exp"] = f"iat+{claims['exp'] - iat}"
            claims["iat"] = "<now>" if iat >= self.since.timestamp() - 1 else iat
        if isinstance(claims.get("jti"), str) and claims["jti"]:
            claims["jti"] = "<jti>"
        return "<jwt " + json.dumps({"header": header, "claims": self.value(claims)}, ensure_ascii=False) + ">"

    def text(self, s):
        for n, pattern in enumerate(self.opaque, 1):
            s = pattern.sub(f"<opaque {n}>", s)
        return ISO.sub(self._ts, ID.sub(self._id, JWT.sub(self._jwt, s)))

    def sort_key(self, s):
        """`blank`, with the ids already numbered written as their numbers: rows that differ only
        by ids made in one millisecond (two link rows of one request, whose ULIDs sort at random)
        then sort by what they point at, the same on both runs."""
        return blank(ID.sub(lambda m: self.ids.get(m.group(0), m.group(0)), s))

    def value(self, v):
        if isinstance(v, str):
            return self.text(v)
        if isinstance(v, list):
            return [self.value(x) for x in v]
        if isinstance(v, dict):
            # Token claims sent as JSON (`POST /auth/session` answers `{ user: <claims> }`): `iat`
            # and `exp` as in a decoded JWT.
            if isinstance(v.get("iat"), int) and isinstance(v.get("exp"), int) and "actor_type" in v:
                v = {**v, "exp": f"iat+{v['exp'] - v['iat']}",
                     "iat": "<now>" if v["iat"] >= self.since.timestamp() - 1 else v["iat"]}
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


def new_ids(changes, known):
    """Ids in the changed rows that the template does not hold. `known(ids)` answers which of
    them the template has anywhere: a row of a bookkeeping table (`workflow_execution`) may name a
    template row of a table the run never changed (the shipping profile of a cart's completion),
    and that id is not new."""
    found = set()
    for added, _ in changes.values():
        for r in added:
            found.update(m.group(0) for m in ID.finditer(r))
    return found - known(found)


_TEMPLATE_TEXT = {}


def template_holds(container, template):
    """`known(ids)` for new_ids: the ids found anywhere in the template's data."""
    def known(ids):
        key = (container, template)
        if key not in _TEMPLATE_TEXT:
            out = subprocess.run(["docker", "exec", container, "pg_dump", "-U", "postgres",
                                  "--data-only", template], capture_output=True, text=True)
            if out.returncode != 0:
                raise RuntimeError(f"pg_dump {template}: {out.stderr.strip()}")
            _TEMPLATE_TEXT[key] = out.stdout
        text = _TEMPLATE_TEXT[key]
        return {i for i in ids if i in text}
    return known


def blank(text):
    return ISO.sub("<ts>", ID.sub("<id>", JWT.sub("<jwt>", text)))


def opaque_columns(table, row, opaque):
    """Columns a scenario declares random on both sides (a salted hash): kept only as present."""
    cols = [c.split(".", 1)[1] for c in opaque if c.startswith(table + ".")]
    if not cols:
        return row
    doc = json.loads(row)
    for c in cols:
        node, parts = doc, c.split(".")
        for p in parts[:-1]:
            node = node.get(p) if isinstance(node, dict) else None
        if isinstance(node, dict) and node.get(parts[-1]) is not None:
            node[parts[-1]] = "<opaque>"
    return json.dumps(doc, sort_keys=True, ensure_ascii=False)


def db_changes(changes, norm, opaque):
    """Changed rows, normalized: `+` added or modified, `-` removed. New ids not seen in the
    answers are numbered in an order both runs agree on (rows sorted with ids blanked)."""
    out = {}
    for t in sorted(changes):
        added, removed = changes[t]
        added = [opaque_columns(t, r, opaque) for r in added]
        for r in sorted(added, key=norm.sort_key):
            norm.text(r)
        out[t] = sorted(["+ " + json.dumps(norm.value(json.loads(r)), sort_keys=True, ensure_ascii=False) for r in added]
                        + ["- " + norm.text(r) for r in removed])
    return out


def reemitted(raw_path):
    """The copies of module events that Medusa's `@EmitEvents` race may have published a second
    time, read from the `.raw` log `record-events.ts` writes next to the event log (a Counter of
    event log lines).

    A module method decorated with `@EmitEvents` emits every message of its context's aggregator
    when it returns, and clears the aggregator only after that emit resolves. Some order module
    methods run two such methods at once on one context (`cancelClaim`, `cancelReturn`,
    `cancelExchange`, `receiveReturn`: `promiseAll([this.update...(.., sharedContext),
    this.confirmOrderChange(.., sharedContext)])`): when the second returns while the first is
    still awaiting its emit (a slow Redis round trip on a busy machine), it emits the same
    uncleared messages again. They are staged in the same workflow group and released with it:
    the same events again, with a later `created_at`. Without load the first emit has resolved
    by then and every event goes out once.

    One emit stamps its messages in one synchronous loop, so a batch is the events of one process,
    group and module (`source`) with one `created_at`. A batch that is exactly an earlier batch of
    the same process, group and module (the same lines, as many times each) is that aggregator
    emitted again. A batch that repeats an earlier one and adds lines is not: a module can update
    the same rows twice in one workflow (an inventory level adjusted for the fulfillment, then
    for the deleted reservations), and that is published twice every time."""
    from collections import Counter, defaultdict
    if not os.path.exists(raw_path):
        return Counter()
    batches = defaultdict(list)  # (pid, group, source, created_at) -> lines
    for text in open(raw_path).read().splitlines():
        if not text:
            continue
        r = json.loads(text)
        m = r.get("metadata") or {}
        if m.get("source") and m.get("eventGroupId") and m.get("created_at"):
            batches[(r.get("pid"), m["eventGroupId"], m["source"], m["created_at"])].append(r["line"])
    runs = defaultdict(list)
    for (pid, group, source, created), lines in batches.items():
        runs[(pid, group, source)].append((created, Counter(lines)))
    copies = Counter()
    for batch in runs.values():
        batch.sort(key=lambda b: b[0])
        for i, (_, lines) in enumerate(batch):
            if any(lines == earlier for _, earlier in batch[:i]):
                copies.update(lines)
    return copies


def read_events(path, norm, marks=()):
    """The events of a run's log, normalized and sorted; the normalized lines of `reemitted()`
    (what the comparison may leave out where the other side has fewer); and for each normalized
    line the steps during which its copies were logged (subscribers run after the answer, so an
    event is logged during its step or a later one)."""
    from collections import Counter, defaultdict
    if not os.path.exists(path):
        return [], Counter(), {}
    lines = [l for l in open(path).read().splitlines() if l]
    for l in sorted(lines, key=norm.sort_key):
        norm.text(l)
    text = lambda l: json.dumps(norm.value(json.loads(l)), sort_keys=True, ensure_ascii=False)
    copies = Counter()
    for l, n in reemitted(path + ".raw").items():
        copies[text(l)] += n
    steps = defaultdict(list)
    for i, l in enumerate(lines):
        during = [name for name, at in marks if at <= i]
        steps[text(l)].append(during[-1] if during else "(before the steps)")
    return sorted(text(l) for l in lines), copies, dict(steps)


def without_race(events, copies, other):
    """`events` without the copies of `reemitted()` that it holds beyond the other side's count:
    an event published twice by Medusa's race on one side only. Returns the events and how many
    were left out."""
    from collections import Counter
    mine, theirs = Counter(events), Counter(other)
    drop = Counter({l: min(n, mine[l] - theirs[l]) for l, n in copies.items() if mine[l] > theirs[l]})
    left = sum(drop.values())
    kept = []
    for l in events:
        if drop[l] > 0:
            drop[l] -= 1
        else:
            kept.append(l)
    return kept, left


def first_diff(a, b, path="$"):
    if type(a) is not type(b):
        return f"{path}: {json.dumps(a)[:160]} != {json.dumps(b)[:160]}"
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
    return None if a == b else f"{path}: {json.dumps(a)[:160]} != {json.dumps(b)[:160]}"


def report_sets(label, ref, cand, steps=None):
    """Compares two sorted lists as multisets. `steps`, for events: per side, the steps each
    line was logged during."""
    from collections import Counter
    same = ref == cand
    print(f"{'ok  ' if same else 'DIFF'} {label}: {len(ref)} / {len(cand)}")
    if not same:
        for x in sorted(set(ref) - set(cand))[:3]:
            print(f"     reference only: {x[:400]}")
        for x in sorted(set(cand) - set(ref))[:3]:
            print(f"     candidate only: {x[:400]}")
        r, c = Counter(ref), Counter(cand)
        repeated = [x for x in sorted(set(r) & set(c)) if r[x] != c[x]]
        for x in repeated[:10]:
            where = ""
            if steps:
                where = (f"\n       logged during: reference {steps[0].get(x, [])}, "
                         f"candidate {steps[1].get(x, [])}")
            print(f"     {r[x]} / {c[x]} times: {x[:300]}{where}")
    return same


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("scenario")
    ap.add_argument("--template", required=True, help="database both runs are copied from")
    ap.add_argument("--container", required=True, help="Postgres docker container")
    ap.add_argument("--redis-container", help="Redis docker container, flushed per run")
    ap.add_argument("--db-url", required=True, help="Postgres URL with {db}")
    ap.add_argument("--redis-url", required=True, help="Redis URL with {n}, a database number per server")
    ap.add_argument("--medusa-cmd", required=True, help="starts Medusa: {port} {db_url} {redis_url} {event_log}")
    ap.add_argument("--rust-cmd", required=True,
                    help="starts rustdusa: {port} {db_url} {medusa_url} {redis_url} {fallback_log}")
    ap.add_argument("--var", action="append", default=[], help="name=value for ${name}")
    ap.add_argument("--var-sql", action="append", default=[], help="name=SQL run on the template")
    ap.add_argument("--migrate-cmd",
                    help="runs Medusa's migrations: {db_url} (for a scenario that installs a module)")
    ap.add_argument("--prefix", default="sdiff")
    ap.add_argument("--ports", default="9301,9302,9303")
    ap.add_argument("--logs", default=".")
    ap.add_argument("--strict-tables", action="store_true", help="also compare Medusa's bookkeeping tables")
    ap.add_argument("--plant-sql", help="self-test: SQL run on the candidate database after its steps; "
                    "the comparison must then fail")
    ap.add_argument("--no-node", action="store_true",
                    help="candidate without Medusa: rustdusa alone, forwarding to a port where nothing "
                    "listens, with its own worker writing the event log (tools/no-node-check.sh)")
    ap.add_argument("--results-dir", help="also write the comparison as <scenario name>.json there")
    a = ap.parse_args()
    a.logs = os.path.abspath(a.logs)

    scenario = json.load(open(a.scenario))
    # A scenario may start both Medusas with feature flags on, or with the RBAC module installed:
    # `"medusa_env": {"MEDUSA_FF_VIEW_CONFIGURATIONS": "true"}`, `{"MEDUSA_RBAC": "true"}`.
    menv_vars = {k: v for k, v in scenario.get("medusa_env", {}).items() if MEDUSA_ENV.fullmatch(k)}
    menv = "".join(f"{k}={shlex.quote(str(v))} " for k, v in menv_vars.items())
    # The RBAC module is Medusa Enterprise Edition: it loads only with a license key of Medusa's
    # that covers `rbac` (MEDUSA_LICENSE_KEY, passed through to both Medusas). Without one the
    # scenario cannot run, and is skipped.
    if "MEDUSA_RBAC" in menv_vars and not os.environ.get("MEDUSA_LICENSE_KEY"):
        print("skipped: MEDUSA_RBAC needs MEDUSA_LICENSE_KEY (a Medusa license covering rbac)")
        sys.exit(0)
    a.template = derived_template(a, menv_vars)
    variables = dict(v.split("=", 1) for v in a.var)
    for v in a.var_sql:
        name, sql = v.split("=", 1)
        variables[name] = psql(a.container, a.template, sql).strip()
    p_ref, p_med, p_rust = a.ports.split(",")
    db_ref, db_cand = f"{a.prefix}_ref", f"{a.prefix}_cand"
    template_hashes = table_hashes(a.container, a.template)
    results, procs = {}, []
    fallback_log = os.path.join(a.logs, f"{a.prefix}-fallback.log")
    if os.path.exists(fallback_log):
        os.remove(fallback_log)
    try:
        for side, db in (("reference", db_ref), ("candidate", db_cand)):
            # Anything written from here on, servers starting up included, is this run's.
            since = dt.datetime.now(dt.timezone.utc) - dt.timedelta(seconds=1)
            clone(a.container, a.template, db)
            url = shlex.quote(a.db_url.format(db=db))
            n = 1 if side == "reference" else 2
            redis = shlex.quote(a.redis_url.format(n=n))
            if a.redis_container:
                subprocess.run(["docker", "exec", a.redis_container, "redis-cli", "-n", str(n), "flushdb"],
                               capture_output=True)
            log = open(os.path.join(a.logs, f"{a.prefix}-{side}.log"), "w")
            events = os.path.join(a.logs, f"{a.prefix}-{side}-events.jsonl")
            for stale in (events, events + ".raw"):
                if os.path.exists(stale):
                    os.remove(stale)
            files_before = files_in(scenario.get("compare_files"))
            if side == "reference":
                procs.append(start(menv + a.medusa_cmd.format(port=p_ref, db_url=url, redis_url=redis,
                                                       event_log=shlex.quote(events)), log))
                base = direct = f"http://127.0.0.1:{p_ref}"
                wait_ready(base)
            elif a.no_node:
                # No Medusa: nothing listens on its port, so whatever rustdusa forwards fails
                # (`502 upstream unavailable`), and rustdusa's own worker consumes the bus and
                # writes the event log (its port of `record-events.ts`).
                direct = f"http://127.0.0.1:{p_med}"
                worker = f"RUSTDUSA_WORKER=on EVENT_LOG={shlex.quote(events)} "
                procs.append(start(menv + worker + a.rust_cmd.format(
                    port=p_rust, db_url=url, redis_url=redis, medusa_url=shlex.quote(direct),
                    fallback_log=shlex.quote(fallback_log)), log))
                base = f"http://127.0.0.1:{p_rust}"
                wait_ready(base, 30)
            else:
                direct = f"http://127.0.0.1:{p_med}"
                procs.append(start(menv + a.medusa_cmd.format(port=p_med, db_url=url, redis_url=redis,
                                                       event_log=shlex.quote(events)), log))
                wait_ready(direct)
                # rustdusa reads the feature flags itself, from the same environment.
                procs.append(start(menv + a.rust_cmd.format(port=p_rust, db_url=url, redis_url=redis,
                                                     medusa_url=shlex.quote(direct),
                                                     fallback_log=shlex.quote(fallback_log)), log))
                base = f"http://127.0.0.1:{p_rust}"
                wait_ready(base, 30)
            marks = []
            answers = run_steps(base, direct, scenario, variables, events, marks,
                                lenient=a.no_node and side == "candidate")
            time.sleep(scenario.get("settle_seconds", 2))  # subscribers and async work
            if side == "candidate" and a.plant_sql:
                psql(a.container, db, a.plant_sql)
            changes = raw_changes(a.container, a.template, template_hashes, db)
            created = new_ids(changes, template_holds(a.container, a.template))
            norm = Normalizer(since, created, scenario.get("opaque_patterns", []))
            results[side] = (norm.value(answers), db_changes(changes, norm, scenario.get("opaque_columns", [])),
                             read_events(events, norm, marks), new_files(scenario.get("compare_files"), files_before, norm))
            for p in procs:
                stop(p)
            procs = []
    finally:
        for p in procs:
            stop(p)

    (ans_r, db_r, ev_r, fi_r), (ans_c, db_c, ev_c, fi_c) = results["reference"], results["candidate"]
    failures = served = 0
    report = {"scenario": a.scenario, "no_node": a.no_node, "steps": [], "tables": {}}
    for step, r, c in zip(scenario["steps"], ans_r, ans_c):
        # rustdusa marks the answers it built (RUSTDUSA_MARK=1); the rest came from Medusa.
        by_rust = c.pop("_served")
        r.pop("_served")
        served += by_rust
        who = "medusa, direct" if step.get("direct") else ("rust" if by_rust else "forwarded")
        d = first_diff(r, c)
        print(f"{'ok  ' if not d else 'DIFF'} {r['step']}: {r['status']} [{who}]" + (f"\n     {d}" if d else ""))
        failures += bool(d)
        report["steps"].append({"name": step["name"], "method": step.get("method", "GET"),
                                "path": step["path"], "direct": bool(step.get("direct")), "who": who,
                                "ok": not d, "status": [r["status"], c["status"]], "diff": d})
    for t in sorted(set(db_r) | set(db_c)):
        if t in BOOKKEEPING and not a.strict_tables:
            print(f"--   table {t}: bookkeeping, not compared")
            continue
        same = report_sets(f"table {t} (changed rows)", db_r.get(t, []), db_c.get(t, []))
        report["tables"][t] = same
        failures += not same
    (ev_r, race_r, where_r), (ev_c, race_c, where_c) = ev_r, ev_c
    (ev_r, left_r), (ev_c, left_c) = without_race(ev_r, race_r, ev_c), without_race(ev_c, race_c, ev_r)
    if left_r or left_c:
        print(f"--   events Medusa's @EmitEvents race published twice, left out: {left_r} / {left_c}")
    report["events"] = report_sets("events published", ev_r, ev_c, (where_r, where_c))
    failures += not report["events"]
    if scenario.get("compare_files"):
        report["files"] = report_sets("files written", fi_r, fi_c)
        failures += not report["files"]
    report["failures"] = failures
    if a.results_dir:
        os.makedirs(a.results_dir, exist_ok=True)
        name = os.path.splitext(os.path.basename(a.scenario))[0] + ".json"
        with open(os.path.join(a.results_dir, name), "w", encoding="utf-8") as f:
            json.dump(report, f, indent=1, ensure_ascii=False)
    print(f"\n{len(ans_r)} steps ({served} answered by rustdusa), {len(set(db_r) | set(db_c))} tables changed, "
          f"{len(ev_r)} events: " + ("same answers, same database, same events" if not failures
                                      else f"{failures} differences"))
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
