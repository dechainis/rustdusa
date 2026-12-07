#!/usr/bin/env python3
"""Checks the workflow execution routes rustdusa answers that recorded cases cannot show.

- The event streams (`GET /admin/workflows-executions/:workflow_id/subscribe` and
  `.../:workflow_id/:transaction_id/subscribe`) never end, so `tools/record.sh` cannot record them.
  For a workflow id Medusa does not register, Medusa writes nothing at all (Node sends the head
  of `res.writeHead` only with the first event): the bytes a client receives in a few seconds
  are compared, and the fallback log tells whether rustdusa answered or forwarded.
- The recorded cases mask timestamps, and `workflow_execution`'s are `timestamp without time
  zone`, which Node reads in its local time zone: the answers with timestamps are compared byte
  for byte with both servers started in two time zones (`TZ`).

One run per time zone on a copy of the fixture, Medusa and rustdusa side by side.

  tools/workflows-check.sh
"""

import argparse
import json
import os
import shlex
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import scenario_diff as sd  # noqa: E402

ZONES = ["America/Lima", "Asia/Kolkata"]
WE = "/admin/workflows-executions"


def get(base, path, token):
    req = urllib.request.Request(base + path, headers={"authorization": token})
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()


def stream(port, path, token, seconds=3):
    """The bytes received in `seconds` after sending the request."""
    s = socket.create_connection(("127.0.0.1", port))
    s.sendall(f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: {token}\r\n"
              f"Accept: text/event-stream\r\n\r\n".encode())
    s.settimeout(0.2)
    got = b""
    end = time.time() + seconds
    while time.time() < end:
        try:
            chunk = s.recv(65536)
            if not chunk:
                break
            got += chunk
        except socket.timeout:
            pass
    s.close()
    return got


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--template", required=True)
    ap.add_argument("--container", required=True)
    ap.add_argument("--redis-container", required=True)
    ap.add_argument("--db-url", required=True)
    ap.add_argument("--redis-url", required=True)
    ap.add_argument("--logs", required=True)
    ap.add_argument("--prefix", required=True)
    ap.add_argument("--ports", required=True)
    a = ap.parse_args()
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    os.makedirs(a.logs, exist_ok=True)
    p_med, p_rust = (int(p) for p in a.ports.split(","))
    medusa_url, rust_url = f"http://127.0.0.1:{p_med}", f"http://127.0.0.1:{p_rust}"
    medusa_sh = shlex.quote(os.path.join(root, "tools", "ref-medusa.sh"))
    rust_sh = shlex.quote(os.path.join(root, "tools", "rust-server.sh"))
    inputs = [json.loads(line) for line in open(os.path.join(root, "rust/inputs/zzzzzzzzzz-workflows.jsonl"))]
    token = inputs[0]["headers"]["authorization"]
    wf_id = sd.psql(a.container, a.template, "select id from workflow_execution where workflow_id = "
                    "'complete-cart' order by created_at limit 1").strip()
    tx = sd.psql(a.container, a.template, f"select transaction_id from workflow_execution where id = '{wf_id}'").strip()
    reads = [
        f"{WE}/{wf_id}",
        f"{WE}/{wf_id}?fields=id,created_at,updated_at",
        f"{WE}/complete-cart/{tx}",
        f"{WE}?transaction_id={tx}",
        f"{WE}?workflow_id=complete-cart&state=done&fields=id,created_at",
    ]
    # (path, answered by rustdusa)
    streams = [
        (f"{WE}/no-such-workflow/subscribe", True),
        (f"{WE}/no-such-workflow/{tx}/subscribe", True),
        (f"{WE}/complete-cart/subscribe", False),
        (f"{WE}/complete-cart/{tx}/subscribe", False),
        (f"{WE}/no-such-workflow/subscribe?fields=id", False),
    ]
    failures = 0

    def check(ok, text):
        nonlocal failures
        print(f"{'ok  ' if ok else 'FAIL'} {text}")
        failures += not ok

    n = 7
    for zone in ZONES:
        db = f"{a.prefix}_{zone.split('/')[1].lower()}"
        sd.psql(a.container, "postgres", f'drop database if exists "{db}" with (force)')
        sd.psql(a.container, "postgres", f'create database "{db}" template "{a.template}"')
        subprocess.run(["docker", "exec", a.redis_container, "redis-cli", "-n", str(n), "flushdb"],
                       check=True, capture_output=True)
        url = shlex.quote(a.db_url.format(db=db))
        redis = shlex.quote(a.redis_url.format(n=n))
        fallback = os.path.join(a.logs, f"{a.prefix}-{db}-fallback.log")
        if os.path.exists(fallback):
            os.remove(fallback)
        procs = []
        try:
            med_log = open(os.path.join(a.logs, f"{a.prefix}-{db}-medusa.log"), "w")
            rust_log = open(os.path.join(a.logs, f"{a.prefix}-{db}-rust.log"), "w")
            procs.append(sd.start(f"TZ={zone} {medusa_sh} {p_med} {url} {redis}", med_log))
            sd.wait_ready(medusa_url, 180)
            procs.append(sd.start(f"TZ={zone} {rust_sh} {p_rust} {url} {shlex.quote(medusa_url)} {redis} "
                                  f"{shlex.quote(fallback)}", rust_log))
            sd.wait_ready(rust_url, 30)

            def forwards():
                return len(open(fallback).read().splitlines()) if os.path.exists(fallback) else 0

            for path in reads:
                before = forwards()
                m, r = get(medusa_url, path, token), get(rust_url, path, token)
                check(m == r and forwards() == before and m[0] == 200,
                      f"{zone}: GET {path} answered by rustdusa, same bytes ({m[0]}, {m[1][:70]}...)")
            for path, answered in streams:
                before = forwards()
                m, r = stream(p_med, path, token), stream(p_rust, path, token)
                served = forwards() == before
                same = m == r if answered else m.split(b"\r\n")[0] == r.split(b"\r\n")[0]
                check(same and served == answered,
                      f"{zone}: stream {path} {'answered' if answered else 'forwarded'}, "
                      f"Medusa sent {len(m)} bytes, rustdusa {len(r)} ({m[:40]!r})")
        finally:
            for p in procs:
                sd.stop(p)
            sd.psql(a.container, "postgres", f'drop database if exists "{db}" with (force)')
    print(f"\nworkflows check: {'all ok' if not failures else f'{failures} failures'}")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
