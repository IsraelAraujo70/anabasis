#!/usr/bin/env python3
"""Runs TLA+ specs on `anabasis tla` and on TLC and compares what a CI job
reads: the exit status, the distinct states, the length of the
counterexample and the invariant it violates (#145).

Cases come from one of:
  --examples ROOT [--max-runtime S]  the exhaustive-search models a
                                     tlaplus/Examples checkout lists in its
                                     manifests, up to S seconds each
  --dir DIR                          every X.tla with an X.cfg under DIR
  --cases FILE                       a JSON list of {id, dir, spec, cfg, flags}

Prints one JSON object per case (both sides and whether they agree) and a
summary; exits 1 when a case disagrees. A case anabasis refuses as
unsupported is counted apart, with what it names: that is a refusal, not a
verdict.

TLC also loads modules from every --classpath (the CommunityModules jar, the
TLAPS library directory; .github/scripts/tla-parity-refs.sh downloads them).

TLC runs from its own copy of the spec's directory, so the files it writes
(states/, trace-explorer specs) never land in the source tree.
"""

import argparse
import concurrent.futures
import glob
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

DISTINCT = re.compile(r"states generated, ([\d,]+) distinct states found")
STATE = re.compile(r"^State (\d+):", re.M)
# the invariant a violation names (an action property is named by TLC 1.7.4
# by its place in the source and by the checker by its name: not compared)
VIOLATED = re.compile(r"^Error: Invariant (\S+) is violated", re.M)
# how anabasis names what it refuses, one line each
UNSUPPORTED = "Error: unsupported: "


def outcome(code, stdout, seconds):
    distinct = DISTINCT.findall(stdout)
    states = [int(n) for n in STATE.findall(stdout)]
    return {
        "exit": code,
        "distinct": int(distinct[-1].replace(",", "")) if distinct else None,
        "trace": max(states) if states else 0,
        "violated": VIOLATED.findall(stdout)[-1:] or None,
        "unsupported": code == 255 and any(l.startswith(UNSUPPORTED) for l in stdout.splitlines()),
        "seconds": round(seconds, 2),
    }


def run(cmd, cwd, timeout):
    t0 = time.monotonic()
    try:
        p = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout)
        return p.returncode, p.stdout + p.stderr, time.monotonic() - t0
    except subprocess.TimeoutExpired as e:
        out = (e.stdout or b"").decode(errors="replace") if isinstance(e.stdout, bytes) else (e.stdout or "")
        return None, out, time.monotonic() - t0


def check(case, args):
    d, spec, cfg, flags = case["dir"], case["spec"], case["cfg"], case.get("flags", [])
    tail = ["-config", cfg, *flags, spec]
    code, out, secs = run([args.anabasis, "tla", *tail], d, args.timeout)
    mine = outcome(code, out, secs)
    mine_text = out
    with tempfile.TemporaryDirectory(dir=args.scratch) as tmp:
        copy = os.path.join(tmp, "spec")
        shutil.copytree(d, copy)
        meta = os.path.join(tmp, "meta")
        code, out, secs = run(
            # each TLC unpacks the standard modules into its own temporary directory
            [args.java, f"-Djava.io.tmpdir={tmp}", f"-Xmx{args.heap}", "-XX:+UseParallelGC", *args.tlc, "-metadir", meta, *tail],
            copy,
            args.timeout,
        )
    theirs = outcome(code, out, secs)
    keys = ("exit", "distinct", "trace", "violated")
    # a run that timed out (no exit status) agrees with nothing, and a
    # refusal is never an agreement, even when TLC also fails
    agree = (
        mine["exit"] is not None
        and not mine["unsupported"]
        and all(mine[k] == theirs[k] for k in keys)
    )
    result = {"id": case["id"], "flags": flags, "anabasis": mine, "tlc": theirs, "agree": agree}
    if mine["unsupported"]:
        result["refused"] = [l[len(UNSUPPORTED):] for l in mine_text.splitlines() if l.startswith(UNSUPPORTED)]
    if not agree and not mine["unsupported"]:
        result["anabasis_tail"] = mine_text[-1500:]
        result["tlc_tail"] = out[-1500:]
    return result


def examples(root, max_runtime):
    cases = []
    for f in sorted(glob.glob(os.path.join(root, "specifications/*/manifest.json"))):
        for mod in json.load(open(f))["modules"]:
            for model in mod["models"]:
                if model["mode"] != "exhaustive search" or model["runtime"] == "unknown":
                    continue
                h, m, s = (int(x) for x in model["runtime"].split(":"))
                if h * 3600 + m * 60 + s > max_runtime:
                    continue
                spec = os.path.join(root, mod["path"])
                cfg = os.path.join(root, model["path"])
                flags = ["-deadlock"] if not model.get("checkDeadlock", True) else []
                cases.append({
                    "id": os.path.relpath(cfg, root),
                    "dir": os.path.dirname(spec),
                    "spec": os.path.basename(spec),
                    "cfg": os.path.relpath(cfg, os.path.dirname(spec)),
                    "flags": flags,
                    "manifest": {k: model.get(k) for k in ("result", "distinctStates")},
                })
    return cases


def directory(root):
    cases = []
    for spec in sorted(glob.glob(os.path.join(root, "**/*.tla"), recursive=True)):
        cfg = spec[:-4] + ".cfg"
        if os.path.exists(cfg):
            cases.append({
                "id": os.path.relpath(cfg, root),
                "dir": os.path.dirname(spec),
                "spec": os.path.basename(spec),
                "cfg": os.path.basename(cfg),
            })
    return cases


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--anabasis", required=True)
    ap.add_argument("--jar", required=True)
    ap.add_argument("--classpath", action="append", default=[], help="what TLC also loads modules from, after its jar: the CommunityModules jar, the TLAPS library directory")
    ap.add_argument("--java", default="java")
    ap.add_argument("--heap", default="2g")
    ap.add_argument("--timeout", type=float, default=300)
    ap.add_argument("--jobs", type=int, default=2)
    ap.add_argument("--scratch", default=None, help="where TLC's copies go (default: the system's temporary directory)")
    ap.add_argument("--workers", default=None, help="also pass -workers N to both sides")
    src = ap.add_mutually_exclusive_group(required=True)
    src.add_argument("--examples")
    src.add_argument("--dir")
    src.add_argument("--cases")
    ap.add_argument("--max-runtime", type=int, default=30)
    ap.add_argument("--only", action="append", default=[], help="keep the cases whose id contains this")
    args = ap.parse_args()
    args.anabasis = os.path.abspath(args.anabasis)
    # TLC runs from a copy of the spec's directory
    jar = os.path.abspath(args.jar)
    if args.classpath:
        path = os.pathsep.join([jar, *(os.path.abspath(c) for c in args.classpath)])
        args.tlc = ["-cp", path, "tlc2.TLC"]
    else:
        args.tlc = ["-jar", jar]

    if args.examples:
        cases = examples(os.path.abspath(args.examples), args.max_runtime)
    elif args.dir:
        cases = directory(os.path.abspath(args.dir))
    else:
        base = os.path.dirname(os.path.abspath(args.cases))
        cases = json.load(open(args.cases))
        for c in cases:
            c["dir"] = os.path.join(base, c["dir"])
    if args.only:
        cases = [c for c in cases if any(o in c["id"] for o in args.only)]
    if args.workers:
        for c in cases:
            c["flags"] = [*c.get("flags", []), "-workers", args.workers]

    agree = disagree = unsupported = 0
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        for r in pool.map(lambda c: check(c, args), cases):
            print(json.dumps(r), flush=True)
            if r["anabasis"]["unsupported"]:
                unsupported += 1
            elif r["agree"]:
                agree += 1
            else:
                disagree += 1
    print(json.dumps({"cases": len(cases), "agree": agree, "unsupported": unsupported, "disagree": disagree}))
    # no case at all is a wrong path or filter, not a pass
    sys.exit(1 if disagree or not cases else 0)


if __name__ == "__main__":
    main()
