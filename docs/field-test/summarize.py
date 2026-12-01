"""Prints the tables of docs/field-report.md from a field-test run and its
triage, so every number in the report comes from a script.

usage: python3 -I summarize.py RESULTS_DIR triage.tsv
"""
import collections
import csv
import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from triage import pattern  # noqa: E402


def ops_on(body, entity, out):
    for op in body:
        if op.get("entity") == entity:
            out.append(op["op"])
        for key in ("body", "then", "else"):
            if isinstance(op.get(key), list):
                ops_on(op[key], entity, out)
    return out


def runs(base):
    out = {}
    for r in csv.DictReader(open(os.path.join(base, "runs.tsv")), delimiter="\t"):
        out[(r["mode"], r["entity"])] = (int(r["exit"]), float(r["seconds"]))
    return out


def main():
    results, triage = sys.argv[1], sys.argv[2]
    projects = sorted(os.listdir(results))
    print("## Per project\n")
    print("| Project | Entities | Processes | Not covered (entries / locations) | Extract | Full check finished | Diagnostic finished |")
    print("|---|---|---|---|---|---|---|")
    per_entity = []
    patterns = collections.Counter()
    patterns_by_project = collections.defaultdict(collections.Counter)
    for p in projects:
        base = os.path.join(results, p)
        ir = json.load(open(os.path.join(base, "extract.json")))
        r = runs(base)
        ents = [e for e in ir["entities"] if e["status"]]
        locs = {u["at"] for u in ir["uncovered"]}
        seen = set()
        for u in ir["uncovered"]:
            key = (u["at"], pattern(u["why"]))
            if key not in seen:
                seen.add(key)
                patterns[key[1]] += 1
                patterns_by_project[key[1]][p] += 1
        full = sum(1 for e in ents if r[("check", e["name"])][0] != 124)
        diag = sum(1 for e in ents if r[("diag", e["name"])][0] != 124)
        print(f"| {p} | {len(ents)} | {len(ir['processes'])} | {len(ir['uncovered'])} / {len(locs)} | "
              f"{float(open(os.path.join(base, 'extract.time')).read()):.2f} s | {full} of {len(ents)} | {diag} of {len(ents)} |")
        for e in ents:
            n = pure = 0
            for proc in ir["processes"]:
                ops = ops_on(proc["body"], e["name"], [])
                if ops:
                    n += 1
                    pure += all(o == "havoc" for o in ops)
            states = seconds = None
            code, secs = r[("diag", e["name"])]
            if code != 124:
                rep = json.load(open(os.path.join(base, "diag", e["name"] + ".json")))
                er = rep["entities"][0]
                states, seconds = er["states"], er["seconds"]
            per_entity.append((p, e["name"], n, pure, code, states, seconds, secs))
    print("\n## Per entity\n")
    print("| Project | Entity | Processes on it | Only havoc it | Full check | Diagnostic: processes kept, states, time |")
    print("|---|---|---|---|---|---|")
    for p, name, n, pure, code, states, seconds, secs in per_entity:
        diag = "budget ran out" if code == 124 else f"{n - pure}, {states} states, {seconds:.1f} s"
        print(f"| {p} | {name} | {n} | {pure} ({round(100 * pure / max(n, 1))}%) | budget ran out | {diag} |")
    print("\n## Not covered, by pattern (distinct locations)\n")
    print("| Pattern | " + " | ".join(projects) + " | Total |")
    print("|---|" + "---|" * (len(projects) + 1))
    for name, total in patterns.most_common():
        cells = " | ".join(str(patterns_by_project[name][p]) for p in projects)
        print(f"| {name} | {cells} | {total} |")
    rows = list(csv.DictReader(open(triage), delimiter="\t"))
    print("\n## Findings, by class\n")
    print("| Project | Findings | Real bug | False alarm (intended) | False alarm (model) | Unsupported pattern | Locations (modeled code) |")
    print("|---|---|---|---|---|---|---|")
    tot = collections.Counter()
    for p in projects:
        c = collections.Counter(r["class"] for r in rows if r["project"] == p)
        locs = len({r["at"] for r in rows if r["project"] == p and r["class"] != "unsupported"})
        n = sum(c.values())
        tot.update(c)
        tot["locations"] += locs
        print(f"| {p} | {n} | {c['bug']} | {c['intended']} | {c['model']} | {c['unsupported']} | {locs} |")
    n = tot["bug"] + tot["intended"] + tot["model"] + tot["unsupported"]
    print(f"| all | {n} | {tot['bug']} | {tot['intended']} | {tot['model']} | {tot['unsupported']} | {tot['locations']} |")
    modeled = tot["bug"] + tot["intended"] + tot["model"]
    print(f"\nfalse alarms among findings on modeled code: {tot['intended'] + tot['model']} of {modeled} "
          f"({100 * (tot['intended'] + tot['model']) / modeled:.1f}%); model only: {tot['model']} "
          f"({100 * tot['model'] / modeled:.1f}%); noise among all findings (false alarms + unsupported): "
          f"{tot['intended'] + tot['model'] + tot['unsupported']} of {n} "
          f"({100 * (tot['intended'] + tot['model'] + tot['unsupported']) / n:.1f}%)")
    print("\n## Unsupported findings, by pattern\n")
    c = collections.Counter(r["pattern or why"] for r in rows if r["class"] == "unsupported")
    for name, k in c.most_common():
        print(f"- {name}: {k}")
    # A location (a write on modeled code) takes the class of its findings:
    # a bug if any is one, else made by the model if any is, else intended.
    by_loc = collections.defaultdict(set)
    for r in rows:
        if r["class"] != "unsupported":
            by_loc[(r["project"], r["at"])].add(r["class"])
    loc = collections.Counter(
        "bug" if "bug" in c else "model" if "model" in c else "intended" for c in by_loc.values())
    n = sum(loc.values())
    print(f"\nlocations on modeled code: {n}; real bug {loc['bug']}, intended {loc['intended']}, model {loc['model']}; "
          f"false alarms {loc['intended'] + loc['model']} of {n} ({100 * (loc['intended'] + loc['model']) / n:.1f}%)")


main()
