"""Lists every finding of a field-test run, one per line, with what the IR
holds at its location, so each can be triaged.

A finding is what `anabasis check` reports: a promise broken on an entity at
one location (terminal-is-final, no-stale-transition,
follows-transition-table and transition-is-guarded), or one status
no-dead-state names. `site` says what the IR holds there: `havoc` (code the
extractor does not follow), `opaque` (a write of a status it cannot
evaluate) or `modeled` (a statement it understood). The diagnostic
(diag/) does not report no-dead-state: leaving processes out can make a
state dead, so it says nothing about the project.

usage: python3 -I findings.py RESULTS_DIR   (prints TSV for every project)
"""
import collections
import glob
import json
import os
import re
import sys

LOCATED = ("terminal-is-final", "no-stale-transition", "follows-transition-table", "transition-is-guarded")


def sites(ir):
    out = collections.defaultdict(set)

    def walk(body):
        for op in body:
            if op["op"] == "havoc":
                out[op["at"]].add("havoc")
            elif op["op"] in ("write", "create"):
                status = op.get("to") if op["op"] == "write" else op.get("status")
                out[op["at"]].add("opaque" if status == "unknown" else "modeled")
            for key in ("body", "then", "else"):
                if isinstance(op.get(key), list):
                    walk(op[key])

    for process in ir["processes"]:
        walk(process["body"])
    return out


def why(ir):
    out = collections.defaultdict(set)
    for u in ir["uncovered"]:
        out[u["at"]].add(re.sub(r"`[^`]*`", "`…`", u["why"]))
    return out


def main():
    print("project\tsource\tentity\tpromise\tat\tsite\ttransitions\tuncovered")
    for project in sorted(os.listdir(sys.argv[1])):
        base = os.path.join(sys.argv[1], project)
        ir = json.load(open(os.path.join(base, "extract.json")))
        kinds, reasons = sites(ir), why(ir)
        for source in ("check", "diag"):
            for path in sorted(glob.glob(os.path.join(base, source, "*.json"))):
                if path.endswith(".ir.json"):
                    continue
                try:
                    report = json.load(open(path))
                except ValueError:
                    continue  # the budget ran out, or an error: runs.tsv says which
                for entity in report["entities"]:
                    for promise in entity["promises"]:
                        name = promise["promise"]
                        for f in promise.get("findings") or []:
                            if name in LOCATED:
                                at = f["at"]
                                k = kinds.get(at, set())
                                site = "havoc" if "havoc" in k else "opaque" if "opaque" in k else "modeled"
                                tr = sorted({f"{t['from']}->{t['to']}" for t in f.get("transitions", [])})
                                print("\t".join([project, source, entity["entity"], name, at, site,
                                                 " ".join(tr), " | ".join(sorted(reasons.get(at, [])))]))
                            elif name == "no-dead-state" and source == "check":
                                print("\t".join([project, source, entity["entity"], name,
                                                 f["state"], "state",
                                                 "unreachable" if f.get("unreachable") else "dead end", ""]))


main()
