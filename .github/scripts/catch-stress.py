#!/usr/bin/env python3
"""The catch-path gate (#111, #115): `anabasis extract` on a project full of try/catch.

    python3 .github/scripts/catch-stress.py ANABASIS [--project catch|consumer]
        [--limit SECONDS] [--memory MB]

`catch` generates the project of catch-project.py (8 services, 320
methods, try blocks around database work nested 3 deep, 2 in a row per
method, with early returns and transactions that queue after-commit hooks
in a loop). `consumer` generates the one of consumer-project.py (6 queue
consumers on an abstract base class, each running a check runner of 4 try
blocks whose middle ones inline a scorer of 3 more, inside the consumer's
inner and outer try, with catches that defer, retry and dead-letter
through more try blocks). Either is run through `extract`. Fails when it
takes more than --limit seconds (it is killed then), when its peak memory
passes --memory MB, or when the IR is not the one the generator plants:
one process per method or consumer, and no try collapsed to "anything may
happen". Copying what follows a try once per place its catch may be taken
made the first blow up (9728cb3: killed at 60 s past 3.6 GB); copying it
into both the runs the catch takes and the ones it does not, for each try
with a `return` in a row, the second (2007970: aborts at 3 GB). The time
and memory go to stdout and, in GitHub Actions, to the job summary.
"""

import argparse
import json
import os
import resource
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
HOOKS = "the hooks queued to run after the commit"
# Generator, its arguments, the processes it plants, and how many not
# covered entries it plants (all queued after-commit hooks, #109).
PROJECTS = {
    "catch": (
        "catch-project.py",
        ["--services", "8", "--methods", "40", "--throws", "6", "--depth", "3", "--tries", "2"],
        8 * 40,
        # In each method that runs a transaction (one in four), the hook
        # each loop iteration queues on its after-commit queue.
        8 * 40 // 4,
    ),
    "consumer": (
        "consumer-project.py",
        ["--consumers", "6", "--throws", "6", "--runner-tries", "4", "--scorer-tries", "3"],
        6,
        0,
    ),
}


def fail(message):
    print(f"catch-stress: {message}", file=sys.stderr)
    sys.exit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("anabasis")
    parser.add_argument("--project", choices=sorted(PROJECTS), default="catch")
    parser.add_argument("--limit", type=float, default=20)
    parser.add_argument("--memory", type=float, default=1500)
    args = parser.parse_args()
    anabasis = os.path.abspath(args.anabasis)
    generator, shape, expected_processes, expected_uncovered = PROJECTS[args.project]
    cap = int(args.memory * 4) << 20

    def limit_memory():
        # A blowup fails here instead of taking the machine down.
        resource.setrlimit(resource.RLIMIT_AS, (cap, cap))

    with tempfile.TemporaryDirectory() as tmp:
        project = os.path.join(tmp, "app")
        subprocess.run(
            [sys.executable, os.path.join(HERE, generator), project, *shape],
            check=True,
            stdout=subprocess.DEVNULL,
        )
        killed = threading.Event()
        start = time.monotonic()
        with open(os.path.join(tmp, "ir.json"), "w+") as stdout, open(
            os.path.join(tmp, "stderr"), "w+"
        ) as stderr:
            proc = subprocess.Popen(
                [anabasis, "extract", project],
                stdout=stdout,
                stderr=stderr,
                preexec_fn=limit_memory,
            )
            timer = threading.Timer(args.limit, lambda: (killed.set(), proc.kill()))
            timer.start()
            # The peak of this process alone: RUSAGE_CHILDREN would also hold
            # what a shell that exec'd this script had run before.
            _, status, usage = os.wait4(proc.pid, 0)
            timer.cancel()
            seconds = time.monotonic() - start
            if killed.is_set():
                fail(f"extract took more than {args.limit:.0f} s, the limit")
            code = os.waitstatus_to_exitcode(status)
            stdout.seek(0)
            stderr.seek(0)
            text, errors = stdout.read(), stderr.read()
    peak = usage.ru_maxrss / 1024
    if code != 0:
        fail(f"extract exited {code} (memory capped at {cap >> 20} MB)\n{errors[-2000:]}")
    ir = json.loads(text)
    processes = len(ir["processes"])
    uncovered = len(ir["uncovered"])
    line = (
        f"extract on the {args.project} project: {seconds:.1f} s (limit {args.limit:.0f} s), "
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
    if processes != expected_processes or uncovered != expected_uncovered or others:
        fail(
            f"expected {expected_processes} processes and {expected_uncovered} not covered, "
            "all queued hooks:\n"
            + json.dumps(others or ir["uncovered"][:5], indent=2)
        )


if __name__ == "__main__":
    main()
