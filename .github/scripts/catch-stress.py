#!/usr/bin/env python3
"""The catch-path gate (#111): `anabasis extract` on a project full of try/catch.

    python3 .github/scripts/catch-stress.py ANABASIS [--limit SECONDS] [--memory MB]

Generates the project of catch-project.py (8 services, 320 methods, try
blocks around database work nested 3 deep, 2 in a row per method, with
early returns and transactions that queue after-commit hooks in a loop) and
runs `extract` on it. Fails when it takes more than --limit seconds (it is
killed then), when its peak memory passes --memory MB, or when the IR is
not the one the generator plants: one process per method, and no try
collapsed to "anything may happen". Writing what follows a try once per
place its catch may be taken made this blow up (9728cb3: killed at 60 s
past 3.6 GB); the time and memory go to stdout and, in GitHub Actions, to
the job summary.
"""

import argparse
import json
import os
import resource
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
SHAPE = ["--services", "8", "--methods", "40", "--throws", "6", "--depth", "3", "--tries", "2"]
PROCESSES = 8 * 40
# The only thing not covered: in each method that runs a transaction (one in
# four), the hook each loop iteration queues on its after-commit queue (#109).
UNCOVERED = PROCESSES // 4
HOOKS = "the hooks queued to run after the commit"


def fail(message):
    print(f"catch-stress: {message}", file=sys.stderr)
    sys.exit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("anabasis")
    parser.add_argument("--limit", type=float, default=20)
    parser.add_argument("--memory", type=float, default=1500)
    args = parser.parse_args()
    anabasis = os.path.abspath(args.anabasis)
    cap = int(args.memory * 4) << 20

    def limit_memory():
        # A blowup fails here instead of taking the machine down.
        resource.setrlimit(resource.RLIMIT_AS, (cap, cap))

    with tempfile.TemporaryDirectory() as tmp:
        project = os.path.join(tmp, "app")
        subprocess.run(
            [sys.executable, os.path.join(HERE, "catch-project.py"), project, *SHAPE],
            check=True,
            stdout=subprocess.DEVNULL,
        )
        start = time.monotonic()
        try:
            out = subprocess.run(
                [anabasis, "extract", project],
                capture_output=True,
                text=True,
                timeout=args.limit,
                preexec_fn=limit_memory,
            )
        except subprocess.TimeoutExpired:
            fail(f"extract took more than {args.limit:.0f} s, the limit")
        seconds = time.monotonic() - start
    peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
    if out.returncode != 0:
        fail(f"extract exited {out.returncode} (memory capped at {cap >> 20} MB)\n{out.stderr[-2000:]}")
    ir = json.loads(out.stdout)
    processes = len(ir["processes"])
    uncovered = len(ir["uncovered"])
    line = (
        f"extract on the catch project: {seconds:.1f} s (limit {args.limit:.0f} s), "
        f"peak {peak:.0f} MB (limit {args.memory:.0f} MB), "
        f"{processes} processes, {uncovered} not covered"
    )
    print(line)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as f:
            f.write(line + "\n")
    if peak > args.memory:
        fail(f"peak memory {peak:.0f} MB is over {args.memory:.0f} MB")
    others = [u for u in ir["uncovered"] if HOOKS not in u["why"]]
    if processes != PROCESSES or uncovered != UNCOVERED or others:
        fail(
            f"expected {PROCESSES} processes and {UNCOVERED} not covered, all queued hooks:\n"
            + json.dumps(others or ir["uncovered"][:5], indent=2)
        )


if __name__ == "__main__":
    main()
