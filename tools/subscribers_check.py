#!/usr/bin/env python3
"""Checks rustdusa's worker on the two subscribers of a plain Medusa against Medusa's own worker.

Two runs on copies of the fixture, as tools/worker_check.py: Medusa in `shared` mode (its worker
runs the subscribers), then Medusa in `server` mode with rustdusa's worker (RUSTDUSA_WORKER=on).
In each, the same events are published:

- `POST /hooks/payment/system_default` and `/hooks/payment/pp_system_default` (Medusa's route
  publishes `payment.webhook_received` with a 5 s delay and 3 attempts);
- `order.created` jobs added to the bus as Medusa adds them, with data that has no
  `order.email` (`{id}`, `{order: {id}}`) and with two that have it (with and without an
  `order.id`).

Expected: every job completes in both runs with the same return value; the address-less
notifications write nothing; each one with an address writes the same `notification` row in both
runs (marked `failure`, there being no `email` provider); both runs log the same events.

  tools/subscribers-check.sh
"""

import argparse
import json
import os
import shlex
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import scenario_diff as sd  # noqa: E402
import worker_check as wc  # noqa: E402

ORDER_EVENTS = [
    ("no order", {"id": "order_check_1"}),
    ("no email", {"order": {"id": "order_check_2"}}),
    ("email", {"order": {"id": "order_check_3", "email": "buyer@example.com"}}),
    ("email, no id", {"order": {"email": "other@example.com"}}),
]

ADD_JOB = """
const { Queue } = require("bullmq")
const [url, name, data] = process.argv.slice(1)
const q = new Queue("events-queue", { prefix: "RedisEventBusService", connection: { url } })
q.add(name, { data: JSON.parse(data), metadata: {} }, { removeOnComplete: true, attempts: 1 })
  .then(() => q.close())
"""


def post(base, path, pk, body):
    req = urllib.request.Request(base + path, data=json.dumps(body).encode(), method="POST")
    req.add_header("content-type", "application/json")
    req.add_header("x-publishable-api-key", pk)
    with urllib.request.urlopen(req, timeout=30) as r:
        return r.status


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--template", required=True)
    ap.add_argument("--container", required=True)
    ap.add_argument("--redis-container", required=True)
    ap.add_argument("--db-url", required=True)
    ap.add_argument("--redis-url", required=True)
    ap.add_argument("--redis-dbs", default="8,9")
    ap.add_argument("--prefix", default="subcheck")
    ap.add_argument("--ports", default="9803,9804")
    ap.add_argument("--logs", default="target/subscribers-check")
    a = ap.parse_args()
    a.logs = os.path.abspath(a.logs)
    os.makedirs(a.logs, exist_ok=True)
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    medusa_sh = shlex.quote(os.path.join(root, "tools", "ref-medusa.sh"))
    rust_sh = shlex.quote(os.path.join(root, "tools", "rust-server.sh"))
    pk = sd.psql(a.container, a.template, "select token from api_key where type = 'publishable' "
                 "and deleted_at is null order by id limit 1").strip()
    p_med, p_rust = a.ports.split(",")
    medusa_url = f"http://127.0.0.1:{p_med}"
    template_hashes = sd.table_hashes(a.container, a.template)
    results, procs = {}, []
    try:
        for side, n in zip(("shared", "worker"), a.redis_dbs.split(",")):
            db = f"{a.prefix}_{side}"
            sd.clone(a.container, a.template, db)
            wc.redis_cli(a.redis_container, n, "flushdb")
            url = shlex.quote(a.db_url.format(db=db))
            redis_url = a.redis_url.format(n=n)
            redis = shlex.quote(redis_url)
            events = os.path.join(a.logs, f"{a.prefix}-{side}-events.jsonl")
            if os.path.exists(events):
                os.remove(events)
            med_log = open(os.path.join(a.logs, f"{a.prefix}-{side}-medusa.log"), "w")
            rust_log_path = os.path.join(a.logs, f"{a.prefix}-{side}-rust.log")
            rust_log = open(rust_log_path, "w")
            if side == "shared":
                procs.append(sd.start(f"MEDUSA_WORKER_MODE=shared {medusa_sh} {p_med} {url} {redis} "
                                      f"{shlex.quote(events)}", med_log))
                sd.wait_ready(medusa_url, 180)
            else:
                procs.append(sd.start(f"MEDUSA_WORKER_MODE=server {medusa_sh} {p_med} {url} {redis}", med_log))
                sd.wait_ready(medusa_url, 180)
                procs.append(sd.start(f"RUSTDUSA_WORKER=on EVENT_LOG={shlex.quote(events)} {rust_sh} {p_rust} "
                                      f"{url} {shlex.quote(medusa_url)} {redis}", rust_log))
                sd.wait_ready(f"http://127.0.0.1:{p_rust}", 30)
            for provider in ("system_default", "pp_system_default"):
                status = post(medusa_url, f"/hooks/payment/{provider}", pk, {"type": "check", "id": provider})
                assert status == 200, status
            for _, data in ORDER_EVENTS:
                subprocess.run(["node", "-e", ADD_JOB, redis_url, "order.created", json.dumps(data)],
                               cwd=os.path.join(root, "reference"), check=True)
            time.sleep(6)  # the webhooks' delay
            counts = wc.wait_drained(a.redis_container, n)
            time.sleep(1)
            jobs = wc.job_accounting(wc.stream(a.redis_container, n))
            changes = sd.raw_changes(a.container, a.template, template_hashes, db)
            notifications = sd.psql(a.container, db, "select json_agg(json_build_object('to', \"to\", "
                                    "'channel', channel, 'status', status, 'trigger_type', trigger_type, "
                                    "'resource_id', resource_id, 'data', data, 'template', template, "
                                    "'provider_id', provider_id, 'id_prefix', split_part(id, '_', 1)) "
                                    "order by created_at) "
                                    "from notification").strip()
            for p in procs:
                sd.stop(p)
            procs = []
            results[side] = {
                "jobs": jobs,
                "counts": counts,
                "tables": sorted(t for t in changes if t not in sd.BOOKKEEPING),
                "notifications": json.loads(notifications) if notifications else None,
                "rust_log": open(rust_log_path).read(),
                "events": sorted(open(events).read().splitlines()) if os.path.exists(events) else [],
            }
            sd.psql(a.container, "postgres", f'drop database if exists "{db}" with (force)')
    finally:
        for p in procs:
            sd.stop(p)

    failures = 0

    def check(ok, text):
        nonlocal failures
        print(f"{'ok  ' if ok else 'FAIL'} {text}")
        failures += not ok

    def outcomes(side):
        out = []
        for j in results[side]["jobs"].values():
            if j["name"] in ("payment.webhook_received", "order.created"):
                outcome = "completed" if "completed" in j["events"] else "failed" if "failed" in j["events"] else "-"
                out.append((j["name"], outcome, j["returnvalue"], j["failedReason"]))
        return out

    s, w = outcomes("shared"), outcomes("worker")
    for side, o in (("shared", s), ("worker", w)):
        print(f"     {side}: tables changed {results[side]['tables']}, "
              f"notifications {json.dumps(results[side]['notifications'])}")
        for name, outcome, rv, reason in o:
            print(f"     {side}: {name} {outcome} {rv or ''}{reason or ''}")
    hooks = lambda o: [x[:3] for x in o if x[0] == "payment.webhook_received"]
    check(hooks(s) == hooks(w) and len(hooks(s)) == 2 and all(x[1:] == ("completed", "[null,null]") for x in hooks(s)),
          "system provider webhooks: completed by both workers with the same return value")
    orders = lambda o: [x for x in o if x[0] == "order.created"]
    so, wo = orders(s), orders(w)
    n = len(ORDER_EVENTS)
    check(len(so) == n and all(x[1:3] == ("completed", "[null,null]") for x in so),
          f"Medusa completes the {n} order.created jobs (the handler catches its errors)")
    check(sorted(x[:3] for x in wo) == sorted(x[:3] for x in so),
          "rustdusa completes them the same way")
    sn = results["shared"]["notifications"] or []
    check(len(sn) == 2 and all(x["status"] == "failure" and x["channel"] == "email" for x in sn)
          and sn[0]["resource_id"] == "order_check_3" and sn[1]["data"] == {},
          "Medusa wrote one notification per order with an address, marked failure")
    check(results["worker"]["notifications"] == sn, "rustdusa wrote the same notifications")
    check(results["shared"]["tables"] == ["notification"] and results["worker"]["tables"] == ["notification"],
          "nothing else written in either run")
    check(results["shared"]["events"] == results["worker"]["events"] and results["shared"]["events"],
          f"the same event log in both runs ({len(results['shared']['events'])} events)")
    print(f"\nsubscribers check: {'all ok' if not failures else f'{failures} failures'}")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
