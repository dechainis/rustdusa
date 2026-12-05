#!/usr/bin/env python3
"""Compare GET answers of Medusa and rustdusa byte for byte, for a list of paths.

Both servers must already run on the same database (reads change nothing, so no copies are
needed). For each path it prints whether the bodies and statuses are identical and whether
rustdusa built the answer itself (it must run with RUSTDUSA_MARK=1) or forwarded it.

  tools/compare_reads.py scenarios/reads-store.txt --medusa http://127.0.0.1:9400 \\
      --rust http://127.0.0.1:9401 --container rustdusa-pg --db medusa_plain

The file has one path per line; blank lines and `#` comments are skipped. `${NAME}` is replaced
by `--var NAME=value` or `--var-sql NAME=SQL` (run with psql in the container). `${PK}` defaults
to the first publishable key and is also sent as the `x-publishable-api-key` header.
"""

import argparse
import hashlib
import re
import subprocess
import sys
import urllib.error
import urllib.request


def get(base, path, headers):
    req = urllib.request.Request(base + path, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status, r.read(), r.headers
    except urllib.error.HTTPError as e:
        return e.code, e.read(), e.headers


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("paths")
    ap.add_argument("--medusa", required=True)
    ap.add_argument("--rust", required=True)
    ap.add_argument("--container")
    ap.add_argument("--db")
    ap.add_argument("--var", action="append", default=[])
    ap.add_argument("--var-sql", action="append", default=[])
    ap.add_argument("--bearer", help="token sent as Authorization: Bearer")
    ap.add_argument("--header", action="append", default=[], help="extra header, `Name: value` (repeatable)")
    ap.add_argument("--show", type=int, default=5, help="differences to print")
    ap.add_argument("--forwarded", action="store_true", help="list the paths rustdusa forwarded")
    a = ap.parse_args()

    def sql(q):
        out = subprocess.run(["docker", "exec", a.container, "psql", "-U", "postgres", "-d", a.db, "-AtX", "-c", q],
                             capture_output=True, text=True, check=True)
        return out.stdout.strip().split("\n")[0]

    variables = dict(v.split("=", 1) for v in a.var)
    for v in a.var_sql:
        name, q = v.split("=", 1)
        variables[name] = sql(q)
    if "PK" not in variables and a.container:
        variables["PK"] = sql("select token from api_key where type = 'publishable' and deleted_at is null order by id limit 1")
    headers = {"x-publishable-api-key": variables.get("PK", "")}
    if a.bearer:
        headers["authorization"] = f"Bearer {a.bearer}"
    for h in a.header:
        name, value = h.split(":", 1)
        headers[name.strip().lower()] = value.strip()

    same = different = served = shown = 0
    for line in open(a.paths):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        path = re.sub(r"\$\{(\w+)\}", lambda m: variables[m.group(1)], line)
        s1, b1, _ = get(a.medusa, path, headers)
        s2, b2, h2 = get(a.rust, path, headers)
        by_rust = h2.get("x-rustdusa-served") == "1"
        served += by_rust
        if a.forwarded and not by_rust:
            print(f"forwarded {s2} {path}")
        if (s1, b1) == (s2, b2):
            same += 1
        else:
            different += 1
            if shown < a.show:
                shown += 1
                print(f"DIFF {s1}/{s2} {'rust' if by_rust else 'forwarded'} {path}")
                i = next((i for i, (x, y) in enumerate(zip(b1, b2)) if x != y), min(len(b1), len(b2)))
                print(f"     medusa: ...{b1[max(0, i - 60):i + 90].decode(errors='replace')}")
                print(f"     rust:   ...{b2[max(0, i - 60):i + 90].decode(errors='replace')}")
    total = same + different
    print(f"{total} paths: {same} identical, {different} different; rustdusa answered {served}, forwarded {total - served}")
    sys.exit(1 if different else 0)


if __name__ == "__main__":
    main()
