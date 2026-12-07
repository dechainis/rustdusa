#!/usr/bin/env python3
"""Writes the report of tools/no-node-check.sh: what rustdusa answers with no Medusa at all.

  tools/no_node_report.py <out dir> <report.md>

Reads `<out>/replay.json` (`rust-anything app replay --json` against tools/no-node-door.sh) and
`<out>/scenarios/*.json` (`tools/scenario_diff.py --no-node --results-dir`), groups what fails by
Medusa endpoint (`rust/app/medusa-routes.json`) and writes the Markdown report.

A failing case or step is one of:
  - forwarded: rustdusa declined it and sent it to Medusa, which is not there (`502`); the
    endpoint, or that variant of it, still needs Node;
  - different: rustdusa answered, but not as Medusa did (or wrote other rows or events), most
    often because an earlier write in the chain needed Medusa and is missing;
  - skipped (scenarios): a value an earlier step should have given was not there.

Python 3.9+ standard library.
"""

import collections
import datetime as dt
import glob
import json
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def endpoints():
    routes = json.load(open(os.path.join(ROOT, "rust/app/medusa-routes.json")))["endpoints"]
    out = []
    for e in routes:
        method, path = e.split(" ", 1)
        segments = ["[^/]+" if re.fullmatch(r":\w+|\{\w+\}", s) else re.escape(s) for s in path.split("/")]
        out.append((method, re.compile("^" + "/".join(segments) + "$"), e))
    # Static paths first: `/admin/products/export` is not `/admin/products/:id`.
    out.sort(key=lambda m: (m[2].count(":"), -len(m[2])))
    return out


ROUTES = endpoints()


def endpoint(method, path):
    path = path.split("?")[0]
    for m, rx, e in ROUTES:
        if m == method and rx.match(path):
            return e
    return f"{method} {path}"


TOML_FIELD = re.compile(r"""^(method|path) = (?:"((?:[^"\\]|\\.)*)"|'([^']*)')\s*$""")


def case_requests():
    """Every recorded case: name -> (method, path), from the `[request]` table of its TOML."""
    out = {}
    for f in glob.glob(os.path.join(ROOT, "rust/app-cases/http/*.toml")):
        fields, section = {}, None
        for line in open(f, encoding="utf-8"):
            line = line.rstrip("\n")
            if line.startswith("["):
                section = line.strip()
                continue
            m = TOML_FIELD.match(line)
            if section == "[request]" and m:
                fields[m.group(1)] = m.group(2) if m.group(2) is not None else m.group(3)
        if "method" in fields and "path" in fields:
            out[os.path.basename(f)[:-5]] = (fields["method"], fields["path"])
    return out


def pct(n, m):
    return f"{100 * n / m:.1f}%" if m else "-"


def commit():
    try:
        return subprocess.run(["git", "-C", ROOT, "rev-parse", "--short", "HEAD"], capture_output=True,
                              text=True).stdout.strip()
    except OSError:
        return "?"


def replay_section(out_dir):
    path = os.path.join(out_dir, "replay.json")
    if not os.path.exists(path):
        return ["## Recorded cases", "", "Not run (`--scenarios-only`).", ""], None
    report = json.load(open(path))
    cases = case_requests()
    failed = {f["case"]: f for f in report.get("failures", [])}
    forwarded = set((report.get("fallback") or {}).get("names", []))
    total, passed = report["total"], report["passed"]
    # A partial run (`--case`): only the failures are known by name, so only they are counted.
    partial = total < len(cases)
    per = collections.defaultdict(lambda: {"cases": 0, "forwarded": [], "different": []})
    for name, (method, p) in cases.items():
        if partial and name not in failed:
            continue
        ep = endpoint(method, p)
        per[ep]["cases"] += 1
        if name in failed:
            per[ep]["forwarded" if name in forwarded else "different"].append(name)
    n_fwd = sum(len(v["forwarded"]) for v in per.values())
    n_diff = sum(len(v["different"]) for v in per.values())
    lines = [
        "## Recorded cases",
        "",
        f"**{passed} of {total} cases ({pct(passed, total)}) answered without Node**, rows and events "
        f"included. {total - passed} fail: {n_fwd} forwarded by rustdusa (still Medusa's), {n_diff} "
        "answered by rustdusa but different (mostly after an earlier write that needed Medusa).",
        "",
        "| Endpoint | Cases | Without Node | Forwarded | Different |",
        "|---|---:|---:|---:|---:|",
    ]
    bad = sorted(((ep, v) for ep, v in per.items() if v["forwarded"] or v["different"]),
                 key=lambda kv: (-(len(kv[1]["forwarded"]) + len(kv[1]["different"])), kv[0]))
    for ep, v in bad:
        ok = v["cases"] - len(v["forwarded"]) - len(v["different"])
        lines.append(f"| `{ep}` | {v['cases']} | {ok} | {len(v['forwarded'])} | {len(v['different'])} |")
    full = sum(1 for v in per.values() if not v["forwarded"] and not v["different"])
    lines += ["", f"Partial run ({total} cases): only the failing ones are listed." if partial
              else f"The other {full} endpoints with cases pass every case without Node.", "",
              "### Failing cases by endpoint", "",
              "A case's effects are cumulative (one reset for the whole chain): a `--case` run of "
              "a case after the first writes fails on its effects even when its answer matches.", ""]
    for ep, v in bad:
        lines.append(f"- `{ep}`")
        for kind in ("forwarded", "different"):
            for name in sorted(v[kind]):
                lines.append(f"  - {kind}: `{name}`")
    lines.append("")
    return lines, (passed, total)


def scenario_section(out_dir):
    files = sorted(glob.glob(os.path.join(out_dir, "scenarios", "*.json")))
    if not files:
        return ["## Scenarios", "", "Not run (`--replay-only`).", ""], None
    steps_total = steps_ok = 0
    rows, per = [], collections.defaultdict(lambda: {"steps": 0, "forwarded": [], "different": [],
                                                     "skipped": []})
    for f in files:
        r = json.load(open(f, encoding="utf-8"))
        name = os.path.splitext(os.path.basename(f))[0]
        ok = sum(1 for s in r["steps"] if s["ok"])
        steps_total += len(r["steps"])
        steps_ok += ok
        tables_bad = sorted(t for t, same in r["tables"].items() if not same)
        rows.append((name, ok, len(r["steps"]), tables_bad, r.get("events", True), r.get("files", True)))
        for s in r["steps"]:
            ep = endpoint(s["method"], s["path"])
            per[ep]["steps"] += 1
            if s["ok"]:
                continue
            kind = ("skipped" if s["status"][1] == "skipped"
                    else "forwarded" if s["who"] != "rust" else "different")
            per[ep][kind].append(f"{name}: {s['name']}")
    clean = sum(1 for _, ok, n, t, e, fi in rows if ok == n and not t and e and fi is not False)
    lines = [
        "## Scenarios",
        "",
        f"**{steps_ok} of {steps_total} steps ({pct(steps_ok, steps_total)}) answered without Node**; "
        f"{clean} of {len(rows)} scenarios identical to plain Medusa in answers, rows and events. "
        "Reference: plain Medusa; candidate: rustdusa alone (`tools/scenario_diff.py --no-node`).",
        "",
        "| Scenario | Steps without Node | Tables that differ | Events |",
        "|---|---:|---|---|",
    ]
    for name, ok, n, tables_bad, events, files_ok in rows:
        t = ", ".join(f"`{x}`" for x in tables_bad) or "-"
        ev = "same" if events else "differ"
        if files_ok is False:
            ev += "; files differ"
        lines.append(f"| `{name}` | {ok}/{n} | {t} | {ev} |")
    bad = sorted(((ep, v) for ep, v in per.items() if v["forwarded"] or v["different"] or v["skipped"]),
                 key=lambda kv: (-(len(kv[1]["forwarded"]) + len(kv[1]["different"]) + len(kv[1]["skipped"])),
                                 kv[0]))
    lines += ["", "### Failing steps by endpoint", "",
              "| Endpoint | Steps | Forwarded | Different | Skipped |", "|---|---:|---:|---:|---:|"]
    for ep, v in bad:
        lines.append(f"| `{ep}` | {v['steps']} | {len(v['forwarded'])} | {len(v['different'])} | "
                     f"{len(v['skipped'])} |")
    lines.append("")
    for ep, v in bad:
        lines.append(f"- `{ep}`")
        for kind in ("forwarded", "different", "skipped"):
            for s in v[kind]:
                lines.append(f"  - {kind}: {s}")
    lines.append("")
    return lines, (steps_ok, steps_total)


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    out_dir, target = sys.argv[1], sys.argv[2]
    replay, cases = replay_section(out_dir)
    scen, steps = scenario_section(out_dir)
    head = [
        "# rustdusa without Node",
        "",
        f"Written by `tools/no-node-check.sh` on {dt.date.today().isoformat()} at commit `{commit()}`: "
        "every recorded case and every scenario with no Medusa running (`MEDUSA_URL` pointing at a "
        "port where nothing listens, rustdusa's own worker on the bus). The measure of ADR-014: the "
        "migration is done when both are 100%.",
        "",
    ]
    if cases:
        head.append(f"- Recorded cases: **{cases[0]} / {cases[1]}** ({pct(*cases)})")
    if steps:
        head.append(f"- Scenario steps: **{steps[0]} / {steps[1]}** ({pct(*steps)})")
    head.append("")
    with open(target, "w", encoding="utf-8") as f:
        f.write("\n".join(head + replay + scen))
    print("\n".join(head))
    print(f"wrote {target}")


if __name__ == "__main__":
    main()
