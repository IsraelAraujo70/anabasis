"""Writes, for each entity with a status in an IR (anabasis extract), the IR
the field test's diagnostic checks: that entity alone, without the processes
whose every statement on it is a havoc. Leaving them out drops behaviours, so
a check of this IR is a diagnostic of the statements anabasis does model,
never a verdict on the project.

usage: python3 -I diagnose.py extract.json OUT_DIR
"""
import json
import sys


def ops_on(body, entity, out):
    for op in body:
        if op.get("entity") == entity:
            out.append(op["op"])
        for key in ("body", "then", "else"):
            if isinstance(op.get(key), list):
                ops_on(op[key], entity, out)
    return out


def main():
    ir = json.load(open(sys.argv[1]))
    for entity in ir["entities"]:
        if not entity["status"]:
            continue
        name = entity["name"]
        kept = []
        for process in ir["processes"]:
            ops = ops_on(process["body"], name, [])
            if ops and all(op == "havoc" for op in ops):
                continue
            kept.append(process)
        diag = dict(ir)
        diag["entities"] = [entity]
        diag["processes"] = kept
        diag["transition_tables"] = [t for t in ir["transition_tables"] if t["entity"] == name]
        diag["promises"] = []
        with open(f"{sys.argv[2]}/{name}.ir.json", "w") as f:
            json.dump(diag, f)


main()
