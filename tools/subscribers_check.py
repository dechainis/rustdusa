#!/usr/bin/env python3
"""Checks rustdusa's worker on the two subscribers of a plain Medusa against Medusa's own worker.

Two runs on copies of the fixture, as tools/worker_check.py: Medusa in `shared` mode (its worker
runs the subscribers), then Medusa in `server` mode with rustdusa's worker (RUSTDUSA_WORKER=on).
In each, the same events are published:

- `POST /hooks/payment/system_default` and `/hooks/payment/pp_system_default` (Medusa's route
  publishes `payment.webhook_received` with a 5 s delay and 3 attempts);
- `order.created` jobs added to the bus as Medusa adds them, with data that has no
  `order.email` (`{id}`, `{order: {id}}`) and with one that has it.

Expected: the webhooks and the address-less notifications complete in both runs with the same
return value and write nothing; the notification with an address is completed by Medusa (which
writes a `notification` row and marks it `failure`, there being no `email` provider) and failed by
rustdusa (not ported), so a Medusa worker can retry it.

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
                                    "'resource_id', resource_id, 'data', data) order by created_at) "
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
    check(len(so) == 3 and all(x[1:3] == ("completed", "[null,null]") for x in so),
          "Medusa completes the three order.created jobs (the handler catches its errors)")
    check(len(wo) == 3 and [x[1] for x in wo].count("completed") == 2
          and all(x[2] == "[null,null]" for x in wo if x[1] == "completed")
          and [x for x in wo if x[1] == "failed"] and "configurable-notifications-handler"
          in [x for x in wo if x[1] == "failed"][0][3],
          "rustdusa completes the two without an address the same way and fails the one with it")
    sn = results["shared"]["notifications"] or []
    check(len(sn) == 1 and sn[0]["to"] == "buyer@example.com" and sn[0]["status"] == "failure"
          and sn[0]["channel"] == "email" and sn[0]["resource_id"] == "order_check_3",
          "Medusa wrote one notification, for the order with an address, and marked it failure")
    check(results["shared"]["tables"] == ["notification"] and results["worker"]["tables"] == [],
          "nothing else written in either run")
    print(f"\nsubscribers check: {'all ok' if not failures else f'{failures} failures'}")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
