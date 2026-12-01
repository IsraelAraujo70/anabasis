#!/usr/bin/env python3
"""The performance gate (#92): `anabasis check` on a large synthetic project.

    python3 .github/scripts/performance.py ANABASIS [--limit SECONDS]

Generates the project of synthetic-project.py (32 entities, 224 processes),
runs `check --format json` on it, and fails when the check takes more than
--limit seconds (it is killed then), when a model goes over its budget, or
when the verdicts are not the ones the generator plants: a slowdown, or a
change of what the check finds, fails the build. The time goes to stdout
and, in GitHub Actions, to the job summary.
"""

import argparse
import collections
import json
import os
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))

# What check reports on the generated project: every entity keeps its
# built-in promises but has no transition table (n/a), except the one in
# four with the planted stale cancel; every user promise holds, except the
# two-row ones, which nothing in the code enforces.
EXPECTED = {
    "entities": {"holds": 104, "n/a": 32, "violated": 24},
    "promises": {"holds": 64, "violated": 4},
}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("anabasis")
    parser.add_argument("--limit", type=float, default=120)
    args = parser.parse_args()
    anabasis = os.path.abspath(args.anabasis)
    with tempfile.TemporaryDirectory() as tmp:
        project = os.path.join(tmp, "app")
        subprocess.run(
            [sys.executable, os.path.join(HERE, "synthetic-project.py"), project],
            check=True,
        )
        subprocess.run([anabasis, "init", project], check=True, stdout=subprocess.DEVNULL)
        start = time.monotonic()
        try:
            out = subprocess.run(
                [anabasis, "check", project, "--format", "json"],
                capture_output=True,
                text=True,
                timeout=args.limit,
            )
        except subprocess.TimeoutExpired:
            fail(f"check took more than {args.limit:.0f} s, the limit")
        seconds = time.monotonic() - start
    if out.returncode not in (0, 1):
        fail(f"check exited {out.returncode}\n{out.stderr}")
    report = json.loads(out.stdout)
    got = {
        "entities": collections.Counter(
            p["verdict"] for e in report["entities"] for p in e["promises"]
        ),
        "promises": collections.Counter(p["verdict"] for p in report["promises"]),
    }
    runs = sum(e["runs"] for e in report["entities"]) + sum(
        p["runs"] for p in report["promises"]
    )
    states = sum(e["states"] for e in report["entities"]) + sum(
        p["states"] for p in report["promises"]
    )
    slowest = sorted(
        [(e["seconds"], e["entity"]) for e in report["entities"]]
        + [(p["seconds"], f'{p["entity"]}: {p["promise"]}') for p in report["promises"]],
        reverse=True,
    )[:3]
    lines = [
        f"check on the synthetic project: {seconds:.1f} s (limit {args.limit:.0f} s)",
        f"{len(report['entities'])} entities, {len(report['promises'])} user promises, "
        f"{runs} checker runs, {states} states",
        "slowest models: " + ", ".join(f"{name} {s:.1f} s" for s, name in slowest),
    ]
    print("\n".join(lines))
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as f:
            f.write("### Performance\n\n" + "\n".join(f"- {l}" for l in lines) + "\n")
    for kind, want in EXPECTED.items():
        if dict(got[kind]) != want:
            fail(f"{kind}: verdicts {dict(got[kind])}, expected {want}")
    if report["uncovered"]:
        fail(f"{len(report['uncovered'])} not covered: {report['uncovered'][0]}")


def fail(why):
    print(f"performance: {why}", file=sys.stderr)
    sys.exit(1)


if __name__ == "__main__":
    main()
