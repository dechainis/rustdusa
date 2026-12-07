#!/usr/bin/env python3
"""Checks that rustdusa's cart writes and Medusa's share Medusa's cart lock.

Runs the plain reference Medusa with `@medusajs/locking-redis` (LOCKING_REDIS_URL, read by
reference/medusa-config.ts) and rustdusa in front of it with RUSTDUSA_LOCKING=redis, on a copy of
the fixture; with `--provider postgres`, Medusa with `@medusajs/locking-postgres`
(LOCKING_POSTGRES=true, its `locking` table made by `medusa db:migrate` on the copy) and rustdusa
with RUSTDUSA_LOCKING=postgres. It checks:

1. A lock held as Medusa's cart workflows hold it (Redis: `medusa_lock:<cart>` = `*`, EX 10;
   Postgres: a `locking` row for the cart with no owner, expiring in 10 s) makes a write sent to
   rustdusa wait; once the lock is deleted rustdusa answers it itself (header `x-rustdusa-served`)
   and the item's quantity changes only then.
2. A lock that stays held: rustdusa gives up after 2 s and forwards; Medusa, blocked by the same
   lock, fails with `Failed to acquire lock for key "<cart>"`, answered as its generic 409 conflict
   (Redis: the provider throws a CONFLICT) or its generic 500 (Postgres: a plain Error), proof that
   Medusa locks in that store.
3. Concurrent writes on one cart, half to Medusa and half to rustdusa, each adding to the same
   line item (Medusa's merge reads the quantity and writes the sum): the final quantity is the
   start plus every quantity a 200 answered, so no write overwrote another.
4. With --control, the same as 3 with rustdusa started without RUSTDUSA_LOCKING (row lock only),
   to show the race the shared lock prevents (reported, not asserted: it depends on timing).

  tools/locking-check.sh [--provider redis|postgres] [--rounds N] [--control]
"""

import argparse
import json
import os
import shlex
import sys
import threading
import time
import urllib.error
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import scenario_diff as sd  # noqa: E402


CONFLICT = ("The request conflicted with another request. You may retry the request with the "
            "provided Idempotency-Key.")
UNKNOWN = "An unknown error occurred."


def http(base, method, path, pk, body=None, timeout=60):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(base + path, data=data, method=method)
    req.add_header("x-publishable-api-key", pk)
    if data is not None:
        req.add_header("content-type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.headers.get("x-rustdusa-served"), json.loads(r.read() or b"null")
    except urllib.error.HTTPError as e:
        text = e.read()
        try:
            doc = json.loads(text)
        except ValueError:
            doc = text.decode(errors="replace")
        return e.code, e.headers.get("x-rustdusa-served"), doc


def redis_cli(container, n, *args):
    return sd.subprocess.run(["docker", "exec", container, "redis-cli", "-n", str(n), *args],
                             capture_output=True, text=True, check=True).stdout.strip()


def quantity(container, db, item):
    return int(sd.psql(container, db, f"select quantity from cart_line_item where id = '{item}'").strip())


def race(med, rust, cart, variant, pk, rounds):
    """`rounds` pairs of adds, one to each server, started together. Answers per side."""
    out = []
    lock = threading.Lock()

    def add(side, base, q, delay):
        time.sleep(delay)
        res = http(base, "POST", f"/store/carts/{cart}/line-items", pk, {"variant_id": variant, "quantity": q})
        with lock:
            out.append((side, q, res[0], res[1], res[2] if res[0] != 200 else None))

    for r in range(rounds):
        # rustdusa's write takes a few milliseconds, Medusa's tens: rustdusa's starts at a
        # different point of Medusa's each round, so some land between its read and its write.
        threads = [threading.Thread(target=add, args=("medusa", med, 1, 0)),
                   threading.Thread(target=add, args=("rust", rust, 2, (r % 10) * 0.012))]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--template", required=True)
    ap.add_argument("--container", required=True)
    ap.add_argument("--redis-container", required=True)
    ap.add_argument("--db-url", required=True)
    ap.add_argument("--redis-url", required=True)
    ap.add_argument("--redis-db", default="7")
    ap.add_argument("--prefix", default="lockcheck")
    ap.add_argument("--ports", default="9801,9802")
    ap.add_argument("--logs", default="target/locking-check")
    ap.add_argument("--rounds", type=int, default=20)
    ap.add_argument("--control", action="store_true")
    ap.add_argument("--provider", choices=["redis", "postgres"], default="redis")
    a = ap.parse_args()
    a.logs = os.path.abspath(a.logs)
    os.makedirs(a.logs, exist_ok=True)
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    medusa_sh = shlex.quote(os.path.join(root, "tools", "ref-medusa.sh"))
    rust_sh = shlex.quote(os.path.join(root, "tools", "rust-server.sh"))
    pk = sd.psql(a.container, a.template, "select token from api_key where type = 'publishable' "
                 "and deleted_at is null order by id limit 1").strip()
    p_med, p_rust = a.ports.split(",")
    med, rust = f"http://127.0.0.1:{p_med}", f"http://127.0.0.1:{p_rust}"
    db = f"{a.prefix}_lock"
    n = a.redis_db
    redis = a.redis_url.format(n=n)
    url = a.db_url.format(db=db)
    failures = 0
    procs = []

    def check(ok, text):
        nonlocal failures
        print(f"{'ok  ' if ok else 'FAIL'} {text}")
        failures += not ok

    pg = a.provider == "postgres"

    def held(key):
        """Takes the lock as `acquireLockStep` does for a cart workflow (no owner, ttl 10)."""
        if pg:
            return sd.psql(a.container, db, "insert into locking (id, owner_id, expiration) values "
                           f"('{key}', null, now() + interval '10 seconds') on conflict do nothing").strip()
        return redis_cli(a.redis_container, n, "SET", f"medusa_lock:{key}", "*", "NX", "EX", "10")

    def free(key):
        if pg:
            sd.psql(a.container, db, f"delete from locking where id = '{key}'")
        else:
            redis_cli(a.redis_container, n, "DEL", f"medusa_lock:{key}")

    def exists(key):
        if pg:
            return sd.psql(a.container, db, f"select count(*) from locking where id = '{key}'").strip() != "0"
        return redis_cli(a.redis_container, n, "EXISTS", f"medusa_lock:{key}") != "0"

    def start_rust(locking):
        env = f"RUSTDUSA_LOCKING={a.provider} " if locking else ""
        log = open(os.path.join(a.logs, f"{a.prefix}-rust-{'lock' if locking else 'nolock'}.log"), "w")
        p = sd.start(f"{env}{rust_sh} {p_rust} {shlex.quote(url)} {shlex.quote(med)} {shlex.quote(redis)}", log)
        sd.wait_ready(rust, 30)
        return p

    def fresh_cart():
        status, _, doc = http(med, "POST", "/store/carts", pk,
                              {"region_id": region, "items": [{"variant_id": wrap, "quantity": 1}]})
        assert status == 200, doc
        return doc["cart"]["id"], doc["cart"]["items"][0]["id"]

    try:
        sd.clone(a.container, a.template, db)
        redis_cli(a.redis_container, n, "flushdb")
        med_log = open(os.path.join(a.logs, f"{a.prefix}-medusa.log"), "w")
        if pg:
            migrate = shlex.quote(os.path.join(root, "tools", "ref-migrate.sh"))
            with open(os.path.join(a.logs, f"{a.prefix}-migrate.log"), "w") as log:
                if sd.subprocess.run(f"LOCKING_POSTGRES=true {migrate} {shlex.quote(url)}", shell=True,
                                     stdout=log, stderr=sd.subprocess.STDOUT).returncode != 0:
                    raise RuntimeError(f"migrating {db} failed: see {log.name}")
            locking_env = "LOCKING_POSTGRES=true"
        else:
            locking_env = f"LOCKING_REDIS_URL={shlex.quote(redis)}"
        procs.append(sd.start(f"{locking_env} {medusa_sh} {p_med} "
                              f"{shlex.quote(url)} {shlex.quote(redis)}", med_log))
        sd.wait_ready(med, 180)
        rust_proc = start_rust(True)
        procs.append(rust_proc)

        _, _, doc = http(med, "GET", "/store/regions", pk)
        region = doc["regions"][0]["id"]
        _, _, doc = http(med, "GET", f"/store/products?handle=gift-wrap&region_id={region}", pk)
        wrap = doc["products"][0]["variants"][0]["id"]

        # 1. Medusa's lock makes rustdusa wait, then rustdusa serves the write.
        cart, item = fresh_cart()
        check(held(cart) in ("OK", "INSERT 0 1"),
              f"held the lock of {cart} as acquireLockStep does ({a.provider}: no owner, ttl 10)")
        result = {}
        started = time.time()
        t = threading.Thread(target=lambda: result.update(
            res=http(rust, "POST", f"/store/carts/{cart}/line-items", pk, {"variant_id": wrap, "quantity": 1}),
            at=time.time()))
        t.start()
        time.sleep(1.0)
        check(quantity(a.container, db, item) == 1 and t.is_alive(),
              "1 s later the write sent to rustdusa still waits and the item is untouched")
        released_at = time.time()
        free(cart)
        t.join()
        status, served, _ = result["res"]
        check(status == 200 and served is not None and result["at"] >= released_at,
              f"after the lock is deleted rustdusa answers it itself ({status}, served={served}, "
              f"{result['at'] - started:.2f} s after it was sent)")
        check(quantity(a.container, db, item) == 2, "and the quantity changed only then (1 -> 2)")
        check(not exists(cart), "rustdusa released the lock")

        # 2. A lock that stays held: rustdusa forwards, Medusa answers 409.
        held(cart)
        started = time.time()
        status, served, doc = http(rust, "POST", f"/store/carts/{cart}/line-items", pk,
                                   {"variant_id": wrap, "quantity": 1})
        took = time.time() - started
        msg = doc.get("message") if isinstance(doc, dict) else doc
        # The step rethrows the provider's `Failed to acquire lock for key "<cart>"`: the Redis
        # provider's is a CONFLICT, which Medusa's error handler answers with its generic conflict
        # message; the Postgres provider's is a plain Error, Medusa's generic 500.
        expected = (500, UNKNOWN) if pg else (409, CONFLICT)
        check((status, msg) == expected and served is None and took >= 4,
              f"held for good: rustdusa forwarded after 2 s and Medusa answered {status} {msg!r} "
              f"({took:.1f} s in all)")
        check(quantity(a.container, db, item) == 2, "and nothing was written")
        free(cart)

        # 3. Concurrent writes through both servers on one item.
        def run_race(label):
            cart, item = fresh_cart()
            answers = race(med, rust, cart, wrap, pk, a.rounds)
            ok = [x for x in answers if x[2] == 200]
            expected = 1 + sum(q for _, q, *_ in ok)
            got = quantity(a.container, db, item)
            by_rust = sum(1 for side, _, status, served, _ in answers if side == "rust" and served)
            others = sorted({f"{side} {status} {json.dumps(doc)[:120]}" for side, _, status, _, doc in answers
                             if status != 200})
            print(f"     {label}: {len(ok)}/{len(answers)} answered 200 ({by_rust} served by rustdusa); "
                  f"quantity {got}, expected {expected}")
            for o in others:
                print(f"     not 200: {o}")
            rows = int(sd.psql(a.container, db, f"select count(*) from cart_line_item where cart_id = '{cart}' "
                               "and deleted_at is null").strip())
            return got == expected and rows == 1, by_rust

        same, by_rust = run_race("shared lock")
        check(same and by_rust > 0,
              f"{a.rounds} rounds of concurrent adds (Medusa +1, rustdusa +2) on one item: no lost update")

        if a.control:
            sd.stop(rust_proc)
            procs.remove(rust_proc)
            procs.append(start_rust(False))
            same, _ = run_race("control, rustdusa without RUSTDUSA_LOCKING")
            print(f"note control: {'no lost update this time' if same else 'lost updates, as expected without the shared lock'}")
    finally:
        for p in procs:
            sd.stop(p)
        sd.psql(a.container, "postgres", f'drop database if exists "{db}" with (force)')
    print(f"\nlocking check: {'all ok' if not failures else f'{failures} failures'}")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
