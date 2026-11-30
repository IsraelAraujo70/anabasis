#!/usr/bin/env python3
"""Follows the README quickstart step by step, as a person would.

Every fenced block between `<!-- quickstart:begin -->` and
`<!-- quickstart:end -->` must be preceded by one directive, so no step of the
quickstart goes untested by accident:

    <!-- quickstart: run -->            run the block with bash; it must exit 0
    <!-- quickstart: run exit=1 -->     the same, and it must exit 1
    <!-- quickstart: output -->         the previous `run` printed exactly this
                                        (durations such as `0.2 s` aside)
    <!-- quickstart: patch DIR -->      apply this diff in DIR, as an editor would
    <!-- quickstart: skip REASON -->    shown to people, not run (say why)

Blocks run in order from the repository root, in one shell environment each.
Fails on the first step that does not do what the README says, and when the
`run` steps together take longer than the budget (10 minutes by default).
"""

import argparse
import os
import re
import subprocess
import sys
import time

DIRECTIVE = re.compile(r"^<!--\s*quickstart:\s*(run|output|patch|skip)\b\s*(.*?)\s*-->$")
DURATION = re.compile(r"\b\d+(?:\.\d+)? s\b")


def blocks(readme: str):
    """The (directive, argument, body, line) of every fenced block in the section."""
    lines = readme.splitlines()
    try:
        start = lines.index("<!-- quickstart:begin -->")
        end = lines.index("<!-- quickstart:end -->")
    except ValueError:
        sys.exit("README.md: no <!-- quickstart:begin --> ... <!-- quickstart:end --> section")
    pending = None
    i = start + 1
    while i < end:
        line = lines[i]
        m = DIRECTIVE.match(line.strip())
        if m:
            if pending:
                sys.exit(f"README.md:{pending[2]}: directive with no block after it")
            pending = (m.group(1), m.group(2), i + 1)
        elif line.startswith("```"):
            if not pending:
                sys.exit(f"README.md:{i + 1}: a quickstart block with no directive before it")
            body = []
            i += 1
            while i < end and not lines[i].startswith("```"):
                body.append(lines[i])
                i += 1
            if i == end:
                sys.exit(f"README.md:{pending[2]}: block not closed")
            yield pending[0], pending[1], "\n".join(body) + "\n", pending[2]
            pending = None
        i += 1
    if pending:
        sys.exit(f"README.md:{pending[2]}: directive with no block after it")


def normalize(text: str) -> str:
    return "\n".join(DURATION.sub("N s", l.rstrip()) for l in text.strip("\n").splitlines())


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--readme", default="README.md")
    parser.add_argument("--budget", type=float, default=600.0, help="seconds")
    args = parser.parse_args()

    with open(args.readme, encoding="utf-8") as f:
        readme = f.read()

    last_output = None
    spent = 0.0
    timings = []
    for kind, arg, body, line in blocks(readme):
        where = f"{args.readme}:{line}"
        if kind == "skip":
            if not arg:
                sys.exit(f"{where}: `skip` needs a reason")
            print(f"--- {where}: skipped ({arg})", flush=True)
        elif kind == "run":
            want = 0
            if arg:
                m = re.fullmatch(r"exit=(\d+)", arg)
                if not m:
                    sys.exit(f"{where}: unknown `run` argument {arg!r}")
                want = int(m.group(1))
            print(f"--- {where}: run\n{body}", flush=True)
            began = time.monotonic()
            done = subprocess.run(
                ["bash", "-euo", "pipefail", "-c", body],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
            )
            took = time.monotonic() - began
            spent += took
            timings.append((where, body.strip().splitlines()[0], took))
            print(done.stdout, end="", flush=True)
            if done.returncode != want:
                print(f"::error file={args.readme},line={line}::exited {done.returncode}, the quickstart says {want}")
                return 1
            last_output = done.stdout
        elif kind == "output":
            if last_output is None:
                sys.exit(f"{where}: `output` with no `run` before it")
            if normalize(last_output) != normalize(body):
                print(f"::error file={args.readme},line={line}::the output differs from the README")
                print("--- the README shows:\n" + normalize(body))
                print("--- the command printed:\n" + normalize(last_output))
                return 1
            print(f"--- {where}: output matches", flush=True)
            last_output = None
        elif kind == "patch":
            if not arg:
                sys.exit(f"{where}: `patch` needs the directory it applies in")
            print(f"--- {where}: patch in {arg}", flush=True)
            done = subprocess.run(["patch", "-p1", "--forward", "-d", arg], input=body, text=True)
            if done.returncode != 0:
                print(f"::error file={args.readme},line={line}::the diff does not apply in {arg}")
                return 1

    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as f:
            f.write("### Quickstart\n\n| Step | First command | Seconds |\n|---|---|---|\n")
            for where, first, took in timings:
                f.write(f"| {where} | `{first}` | {took:.0f} |\n")
            f.write(f"| total | | {spent:.0f} (budget {args.budget:.0f}) |\n")
    print(f"--- the quickstart's commands took {spent:.0f} s (budget {args.budget:.0f} s)")
    if spent > args.budget:
        print(f"::error::the quickstart took {spent:.0f} s, over its {args.budget:.0f} s budget")
        return 1
    if not timings:
        print("::error::the quickstart has no step to run")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
