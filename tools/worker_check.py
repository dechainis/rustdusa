#!/usr/bin/env python3
"""Check rustdusa's bus worker against Medusa's: the same scenario, with the queue consumed by each.

Runs a scenario (scenarios/*.json) twice, each time from a fresh copy of the same database and an
empty Redis database, with rustdusa in front of Medusa both times:

  shared: Medusa in `shared` mode (its BullMQ worker consumes `events-queue`), rustdusa's worker off
  worker: Medusa in `server` mode (no worker), rustdusa with RUSTDUSA_WORKER=on consuming the queue

The reference's `record-events` subscriber (`EVENT_LOG`) is the observable: Medusa's worker runs it
in `shared`; in `worker` rustdusa's port of it writes the log and Medusa's own log must stay empty.
Then it checks that

  - answers, changed rows and logged events are the same (ids and dates normalized, as
    tools/scenario_diff.py does; events compared as a multiset, so a duplicate shows, but for
    the copies Medusa's `@EmitEvents` race publishes, told by `EVENT_LOG.raw`),
  - `EVENT_LOG.raw` is the same: each event with the same metadata keys (dates, group ids and
    the process blanked), the same events grouped under one `eventGroupId`, and on each side the
    `.raw` lines are exactly the log's lines,
  - in each run every job BullMQ's events stream says was added was completed exactly once, none
    failed, and the queue ends empty (wait, active, prioritized, delayed, no lock left),
  - the jobs (name, outcome, return value) are the same in both runs,
  - in `worker`, Medusa processed nothing and rustdusa logged every job.

Python 3.9+ standard library; Redis through `docker exec <container> redis-cli`.
`tools/worker-check.sh` wraps this with the local defaults.
"""

import argparse
import collections
import datetime as dt
import json
import os
import shlex
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import scenario_diff as sd  # noqa: E402

QUEUE = "RedisEventBusService:events-queue"


def redis_cli(container, n, *args):
    out = subprocess.run(["docker", "exec", container, "redis-cli", "-n", str(n), *args],
                         capture_output=True, text=True)
    if out.returncode != 0:
        raise RuntimeError(f"redis-cli {args}: {out.stderr.strip()}")
    return out.stdout


def queue_counts(container, n):
    def num(*args):
        return int(redis_cli(container, n, *args).strip() or 0)
    return {
        "wait": num("LLEN", f"{QUEUE}:wait"),
        "active": num("LLEN", f"{QUEUE}:active"),
        "prioritized": num("ZCARD", f"{QUEUE}:prioritized"),
        "delayed": num("ZCARD", f"{QUEUE}:delayed"),
        "failed": num("ZCARD", f"{QUEUE}:failed"),
        "locks": len([k for k in redis_cli(container, n, "--scan", "--pattern", f"{QUEUE}:*:lock").split() if k]),
    }


def wait_drained(container, n, timeout=60):
    """Until nothing waits or runs, twice in a row half a second apart."""
    end, quiet = time.time() + timeout, 0
    while time.time() < end:
        c = queue_counts(container, n)
        busy = c["wait"] + c["active"] + c["prioritized"] + c["delayed"]
        quiet = quiet + 1 if busy == 0 else 0
        if quiet >= 2:
            return c
        time.sleep(0.5)
    return queue_counts(container, n)


def stream(container, n):
    """BullMQ's events stream (`<queue>:events`) as a list of field dicts, oldest first."""
    out = redis_cli(container, n, "--json", "XRANGE", f"{QUEUE}:events", "-", "+")
    entries = json.loads(out) if out.strip() else []
    return [dict(zip(fields[::2], fields[1::2])) for _, fields in entries]


def job_accounting(entries):
    """Per job id: its name and the events it went through."""
    jobs = collections.OrderedDict()
    for e in entries:
        jid = e.get("jobId")
        if jid is None:
            continue
        job = jobs.setdefault(jid, {"name": None, "events": [], "returnvalue": None, "failedReason": None})
        job["events"].append(e["event"])
        if e["event"] == "added":
            job["name"] = e.get("name")
        if e["event"] == "completed":
            job["returnvalue"] = e.get("returnvalue")
        if e["event"] == "failed":
            job["failedReason"] = e.get("failedReason")
    return jobs


KEPT_KEYS = ("source", "object", "action")


def raw_view(events_log, norm):
    """`EVENT_LOG.raw` (written by `record-events.ts` in `shared`, by rustdusa's port of it in
    `worker`), normalized: per entry, its event line and its metadata, the values that differ by
    run (dates, the group id) reduced to `<set>`; the groups (which lines went out under one
    `eventGroupId`); and whether the `.raw` lines carry exactly the lines of `EVENT_LOG`, in order.
    `norm` must already have numbered the run's ids (call after `read_events`)."""
    path = events_log + ".raw"
    if not os.path.exists(path):
        return [], [], not os.path.exists(events_log) or os.path.getsize(events_log) == 0
    records = [json.loads(l) for l in open(path, encoding="utf-8").read().splitlines() if l]
    text = lambda line: json.dumps(norm.value(json.loads(line)), sort_keys=True, ensure_ascii=False)
    entries, groups = [], collections.defaultdict(list)
    for r in records:
        m = r.get("metadata") or {}
        meta = {k: (v if k in KEPT_KEYS or v is None else "<set>") for k, v in m.items()}
        line = text(r["line"])
        entries.append(json.dumps({"line": line, "metadata": meta}, sort_keys=True, ensure_ascii=False))
        if m.get("eventGroupId") is not None:
            groups[m["eventGroupId"]].append(line)
    logged = open(events_log, encoding="utf-8").read().splitlines() if os.path.exists(events_log) else []
    same_lines = [r["line"] for r in records] == [l for l in logged if l]
    return sorted(entries), sorted(json.dumps(sorted(g), ensure_ascii=False) for g in groups.values()), same_lines


def check_side(label, jobs, counts):
    """Every added job completed exactly once, nothing failed or left behind."""
    problems = []
    for jid, j in jobs.items():
        ev = collections.Counter(j["events"])
        if ev["added"] != 1:
            problems.append(f"job {jid} added {ev['added']} times")
        if ev["completed"] != 1:
            problems.append(f"job {jid} ({j['name']}) completed {ev['completed']} times")
        if ev["failed"]:
            problems.append(f"job {jid} ({j['name']}) failed: {j['failedReason']}")
        if ev["stalled"]:
            problems.append(f"job {jid} ({j['name']}) stalled {ev['stalled']} times")
    for k, v in counts.items():
        if v:
            problems.append(f"queue {k}: {v} left")
    ok = not problems
    print(f"{'ok  ' if ok else 'FAIL'} {label}: {len(jobs)} jobs added, "
          f"{sum(j['events'].count('completed') for j in jobs.values())} completed, queue {counts}")
    for p in problems[:10]:
        print(f"     {p}")
    return ok


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("scenario")
    ap.add_argument("--template", required=True)
    ap.add_argument("--container", required=True, help="Postgres docker container")
    ap.add_argument("--redis-container", required=True, help="Redis docker container")
    ap.add_argument("--db-url", required=True, help="Postgres URL with {db}")
    ap.add_argument("--redis-url", required=True, help="Redis URL with {n}")
    ap.add_argument("--redis-dbs", default="4,5", help="Redis databases of the two runs")
    ap.add_argument("--var-sql", action="append", default=[])
    ap.add_argument("--prefix", default="wcheck")
    ap.add_argument("--ports", default="9701,9702")
    ap.add_argument("--logs", default="target/worker-check")
    a = ap.parse_args()
    a.logs = os.path.abspath(a.logs)
    os.makedirs(a.logs, exist_ok=True)
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    medusa_sh = shlex.quote(os.path.join(root, "tools", "ref-medusa.sh"))
    rust_sh = shlex.quote(os.path.join(root, "tools", "rust-server.sh"))

    scenario = json.load(open(a.scenario))
    variables = {}
    for v in a.var_sql:
        name, sql = v.split("=", 1)
        variables[name] = sd.psql(a.container, a.template, sql).strip()
    p_med, p_rust = a.ports.split(",")
    # The scenario's `"medusa_env"` (feature flags, the MFA key) on both Medusas and both rustdusas,
    # as tools/scenario_diff.py passes it.
    menv = "".join(f"{k}={shlex.quote(str(v))} " for k, v in scenario.get("medusa_env", {}).items()
                   if sd.MEDUSA_ENV.fullmatch(k))
    template_hashes = sd.table_hashes(a.container, a.template)
    results, procs = {}, []
    try:
        for side, n in zip(("shared", "worker"), a.redis_dbs.split(",")):
            since = dt.datetime.now(dt.timezone.utc) - dt.timedelta(seconds=1)
            db = f"{a.prefix}_{side}"
            sd.clone(a.container, a.template, db)
            redis_cli(a.redis_container, n, "flushdb")
            url = shlex.quote(a.db_url.format(db=db))
            redis = shlex.quote(a.redis_url.format(n=n))
            events = os.path.join(a.logs, f"{a.prefix}-{side}-events.jsonl")
            medusa_events = os.path.join(a.logs, f"{a.prefix}-{side}-medusa-events.jsonl")
            for f in (events, medusa_events, events + ".raw", medusa_events + ".raw"):
                if os.path.exists(f):
                    os.remove(f)
            med_log_path = os.path.join(a.logs, f"{a.prefix}-{side}-medusa.log")
            rust_log_path = os.path.join(a.logs, f"{a.prefix}-{side}-rust.log")
            med_log, rust_log = open(med_log_path, "w"), open(rust_log_path, "w")
            medusa_url = f"http://127.0.0.1:{p_med}"
            if side == "shared":
                med_cmd = f"MEDUSA_WORKER_MODE=shared {medusa_sh} {p_med} {url} {redis} {shlex.quote(events)}"
                rust_cmd = f"RUSTDUSA_WORKER=off {rust_sh} {p_rust} {url} {shlex.quote(medusa_url)} {redis}"
            else:
                med_cmd = f"MEDUSA_WORKER_MODE=server {medusa_sh} {p_med} {url} {redis} {shlex.quote(medusa_events)}"
                rust_cmd = (f"RUSTDUSA_WORKER=on EVENT_LOG={shlex.quote(events)} "
                            f"{rust_sh} {p_rust} {url} {shlex.quote(medusa_url)} {redis}")
            procs.append(sd.start(menv + med_cmd, med_log))
            sd.wait_ready(medusa_url, 120)
            procs.append(sd.start(menv + rust_cmd, rust_log))
            base = f"http://127.0.0.1:{p_rust}"
            sd.wait_ready(base, 30)
            answers = sd.run_steps(base, medusa_url, scenario, variables)
            time.sleep(scenario.get("settle_seconds", 2))
            counts = wait_drained(a.redis_container, n)
            time.sleep(1)  # the event log of the last job
            jobs = job_accounting(stream(a.redis_container, n))
            changes = sd.raw_changes(a.container, a.template, template_hashes, db)
            created = sd.new_ids(changes, sd.template_holds(a.container, a.template))
            norm = sd.Normalizer(since, created, scenario.get("opaque_patterns", []))
            for p in procs:
                sd.stop(p)
            procs = []
            med_log.close()
            rust_log.close()
            med_text, rust_text = open(med_log_path).read(), open(rust_log_path).read()
            results[side] = {
                "answers": norm.value(answers),
                "db": sd.db_changes(changes, norm, scenario.get("opaque_columns", [])),
                # The lines and the copies Medusa's `@EmitEvents` race published twice.
                "events": sd.read_events(events, norm)[:2],
                "raw": raw_view(events, norm),
                "event_names": [json.loads(l)["name"] for l in open(events).read().splitlines() if l]
                if os.path.exists(events) else [],
                "medusa_events": os.path.exists(medusa_events) and os.path.getsize(medusa_events) > 0,
                "jobs": jobs,
                "counts": counts,
                "medusa_processing": med_text.count("Processing "),
                "rust_completed": rust_text.count(" completed ("),
                "rust_failed": rust_text.count(" failed: "),
            }
    finally:
        for p in procs:
            sd.stop(p)

    s, w = results["shared"], results["worker"]
    failures = 0
    for step, x, y in zip(scenario["steps"], s["answers"], w["answers"]):
        x.pop("_served")
        y.pop("_served")
        d = sd.first_diff(x, y)
        if d:
            print(f"DIFF answer {step['name']}: {d}")
            failures += 1
    print(f"{'ok  ' if not failures else 'DIFF'} answers: {len(s['answers'])} steps")
    for t in sorted(set(s["db"]) | set(w["db"])):
        if t in sd.BOOKKEEPING:
            continue
        failures += not sd.report_sets(f"table {t} (changed rows)", s["db"].get(t, []), w["db"].get(t, []))
    (ev_s, race_s), (ev_w, race_w) = s["events"], w["events"]
    (ev_s, left_s), (ev_w, left_w) = sd.without_race(ev_s, race_s, ev_w), sd.without_race(ev_w, race_w, ev_s)
    if left_s or left_w:
        print(f"--   events Medusa's @EmitEvents race published twice, left out: {left_s} / {left_w}")
    failures += not sd.report_sets("events logged (record-events)", ev_s, ev_w)
    # EVENT_LOG.raw: the same events with the same metadata keys, grouped alike, and on each side
    # the `.raw` lines are the log's lines. With race copies left out, compared as sets.
    (raw_s, groups_s, lines_s), (raw_w, groups_w, lines_w) = s["raw"], w["raw"]
    if left_s or left_w:
        raw_s, raw_w = sorted(set(raw_s)), sorted(set(raw_w))
        groups_s, groups_w = sorted(set(groups_s)), sorted(set(groups_w))
    failures += not sd.report_sets("EVENT_LOG.raw (line and metadata)", raw_s, raw_w)
    failures += not sd.report_sets("EVENT_LOG.raw (event groups)", groups_s, groups_w)
    print(f"{'ok  ' if lines_s and lines_w else 'FAIL'} EVENT_LOG.raw holds the log's lines: "
          f"shared {'yes' if lines_s else 'no'}, worker {'yes' if lines_w else 'no'}")
    failures += not (lines_s and lines_w)
    same_order = s["event_names"] == w["event_names"]
    print(f"{'ok  ' if same_order else 'note'} event order: {'same' if same_order else 'differs'}")
    failures += not check_side("shared: BullMQ jobs", s["jobs"], s["counts"])
    failures += not check_side("worker: BullMQ jobs", w["jobs"], w["counts"])
    key = lambda jobs: sorted(f"{j['name']} {'completed' if 'completed' in j['events'] else 'not completed'} "
                              f"{j['returnvalue']}" for j in jobs.values())
    failures += not sd.report_sets("jobs (name, outcome, return value)", key(s["jobs"]), key(w["jobs"]))
    n_jobs = len(w["jobs"])
    ok = (w["medusa_processing"] == 0 and not w["medusa_events"] and w["rust_completed"] == n_jobs
          and w["rust_failed"] == 0 and s["medusa_processing"] > 0)
    print(f"{'ok  ' if ok else 'FAIL'} who processed: shared run Medusa logged {s['medusa_processing']} "
          f"'Processing' lines; worker run Medusa {w['medusa_processing']} (event log "
          f"{'written' if w['medusa_events'] else 'empty'}), rustdusa completed {w['rust_completed']} "
          f"of {n_jobs} jobs, failed {w['rust_failed']}")
    failures += not ok
    print(f"\n{a.scenario}: {n_jobs} jobs, {len(ev_w)} events: "
          + ("same processing, nothing lost or duplicated" if not failures else f"{failures} differences"))
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
