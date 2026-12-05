#!/usr/bin/env python3
"""Rewrite the unit table of rust/MAP.md from the facts: every endpoint Medusa serves
(rust/app/medusa-routes.json) against the routes the front door answers (rust/app/src/main.rs).

A unit is a resource of an API (`store/carts`). Its state in the table is measured: `done` when
every endpoint has a route in the front door, `partial`, or `open`. Claims and notes written in
the table by hand (the last two columns) are kept.

  tools/map.py            # print the totals
  tools/map.py --write    # update rust/MAP.md between its markers
"""
import collections
import json
import re
import sys

ROOT = __file__.rsplit("/", 2)[0]
BEGIN, END = "<!-- units:begin -->", "<!-- units:end -->"


def shape(path):
    return re.sub(r"(:\w+|\{\w+\})", "*", path)


def main():
    endpoints = json.load(open(f"{ROOT}/rust/app/medusa-routes.json"))["endpoints"]
    router = open(f"{ROOT}/rust/app/src/main.rs").read()
    # `.route("/path", read(...))` is a GET; `.route("/path", write(METHOD, ...))` names its method.
    ported = set()
    # `read_write(get, METHOD, ...)` is a GET and that method; a route with a `// ported: POST,
    # DELETE` comment right above it (an `any(...)` handler) has the methods it names.
    for comment, path in re.findall(r'(?:// ported: ([A-Z, ]+)\n\s*)?\.route\(\s*"([^"]+)"', router):
        if comment:
            for method in re.findall(r"[A-Z]+", comment):
                ported.add(f"{method} {shape(path)}")
    for path, kind in re.findall(r'\.route\(\s*"([^"]+)",\s*(\w+)\(', router):
        methods = {"read": ["GET"]}.get(kind)
        if kind == "read_write":
            m = re.search(re.escape(f'"{path}"') + r',\s*read_write\([^"]*"([A-Z]+)"', router)
            methods = ["GET"] + ([m.group(1)] if m else [])
        if methods is None:
            m = re.search(re.escape(f'"{path}"') + r',\s*\w+\(\s*&?\[?([A-Z, "]+)', router)
            methods = re.findall(r"[A-Z]+", m.group(1)) if m else []
        for method in methods:
            ported.add(f"{method} {shape(path)}")

    units = collections.OrderedDict()
    for e in endpoints:
        method, path = e.split(" ", 1)
        parts = path.strip("/").split("/")
        unit = "/".join(parts[:2]) if parts[0] in ("store", "admin") else parts[0]
        units.setdefault(unit, []).append((e, f"{method} {shape(path)}" in ported))

    notes = {}
    try:
        text = open(f"{ROOT}/rust/MAP.md").read()
        for line in text.split(BEGIN)[1].split(END)[0].splitlines():
            cells = [c.strip() for c in line.strip("|").split("|")]
            if len(cells) == 5 and cells[0].startswith("`"):
                notes[cells[0].strip("`")] = (cells[3], cells[4])
    except (FileNotFoundError, IndexError):
        text = None

    rows, total_done = [], 0
    areas = ["store", "auth", "hooks", "cloud", "rbac", "admin"]
    rank = lambda unit: (areas.index(unit.split("/")[0]) if unit.split("/")[0] in areas else len(areas), unit)
    for unit, items in sorted(units.items(), key=lambda kv: rank(kv[0])):
        done = sum(ok for _, ok in items)
        total_done += done
        state = "done" if done == len(items) else "partial" if done else "open"
        claim, note = notes.get(unit, ("", ""))
        rows.append(f"| `{unit}` | {state} | {done}/{len(items)} | {claim} | {note} |")
    table = "\n".join(
        [f"{total_done} of {len(endpoints)} endpoints answered by rustdusa "
         f"({100 * total_done / len(endpoints):.1f}%).", "",
         "| Unit | State | Endpoints | Claimed by | Notes |", "| --- | --- | --- | --- | --- |"] + rows)
    print(f"{total_done} of {len(endpoints)} endpoints, {len(units)} units: "
          f"{sum('| done |' in r for r in rows)} done, {sum('| partial |' in r for r in rows)} partial")
    if "--write" in sys.argv:
        if text is None or BEGIN not in text:
            sys.exit("rust/MAP.md has no unit markers")
        head, rest = text.split(BEGIN, 1)
        open(f"{ROOT}/rust/MAP.md", "w").write(head + BEGIN + "\n" + table + "\n" + END + rest.split(END, 1)[1])


if __name__ == "__main__":
    main()
