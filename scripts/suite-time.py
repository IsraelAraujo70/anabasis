#!/usr/bin/env python3
"""Where the time of a suite that already ran went, and how much of it waited for `http_rate_limit`.

    scripts/suite-time.py FOLDER... --limit MAX/PER_MS [--login METHOD:PATH] [--routes FILE] [--json]

Each FOLDER is what one `anabasis run DIR` wrote: the evidence (`run-*/steps.jsonl`, at any depth) and
`suite.json` when there is one. Give one FOLDER for each process (a shard, a night). It only reads, needs
nothing but Python 3.9, and takes a suite that is still running. Only totals come out: no path, body, name
of a spec, or name or address of a service.

--limit   the `http_rate_limit` of the project, such as 3/1000.
--login   where an `http_login` persona logs in. The evidence does not show it, and it counts too.
--routes  the routes of the service, one in each line (`/orders/{id}`), for what the waits would be if
          the project gave them. A path of no route waits as today.

`steps.jsonl` has how long each step took, and not when it began nor how long it waited. The limit is
kept by a rule without chance, so this plays the suite again on a clock of its own and works out each
wait: what is left of a step is the answer of the service. The same clock then says what the waits would
be with other rules. Runs at the same time have a service each, so each slot has its own clock. It knows
nothing of `http_rate_limit.clear`: of a suite with it, only `http_rate_limit` and `phases_s` are right.
"""

import argparse
import calendar
import collections
import json
import pathlib
import re
import statistics
import sys
import time

MARGIN = 5.0  # of pace.rs
ID = re.compile(r"(?!v\d+$).*\d.*|[a-f-]{16,}", re.I)


# --- rules: which requests share a limit


def segments(path):
    return [part for part in re.split(r"[?#]", path)[0].split("/") if part]


def as_today(ask):
    """What pace.rs does: only how many segments."""
    return (ask["to"], ask["method"], len(segments(ask["path"])))


def without_ids(ask):
    """The best there is: a route for each path, but for the parts that look like an id."""
    return (ask["to"], ask["method"], tuple("*" if ID.fullmatch(s) else s for s in segments(ask["path"])))


def with_routes(routes):
    """The route of the project that takes the path, the one with more fixed parts first."""
    parts = [[None if s[:1] in "{:" else s for s in segments(route)] for route in routes]
    parts.sort(key=lambda route: sum(s is None for s in route))

    def rule(ask):
        path = segments(ask["path"])
        for i, route in enumerate(parts):
            if len(route) == len(path) and all(r in (None, s) for r, s in zip(route, path)):
                return (ask["to"], ask["method"], "route", i)
        return as_today(ask)

    return rule


def may_be_one(a, b):
    """Whether one route of a service could take both paths."""
    same = a[:2] == b[:2] and len(a[2]) == len(b[2])
    return same and all(x == y or "*" in (x, y) for x, y in zip(a[2], b[2]))


class Pace:
    """`runner/pace.rs`, on a clock that is given."""

    def __init__(self, limit, rule):
        (self.most, self.window), self.rule = limit, rule
        self.answered = collections.defaultdict(list)

    def copy(self):
        other = Pace((self.most, self.window), self.rule)
        other.answered.update({route: times[:] for route, times in self.answered.items()})
        return other

    def wait(self, asks, now):
        wait = 0.0
        for route, burst in collections.Counter(map(self.rule, asks)).items():
            times = self.answered[route]
            leaves = len(times) - max(self.most - burst, 0) - 1
            if leaves >= 0:
                wait = max(wait, times[leaves] + self.window + MARGIN - now)
        return wait

    def done(self, asks, now):
        for ask in asks:
            times = self.answered[self.rule(ask)]
            times.append(now)
            del times[: -self.most]


class CarefulPace(Pace):
    """Without the routes: waits for whatever one route could take together with this request."""

    def __init__(self, limit, rule):
        super().__init__(limit, rule)
        self.recent = []

    def wait(self, asks, now):
        self.recent = [(at, r) for at, r in self.recent if at + self.window + MARGIN > now]
        routes, wait = [self.rule(ask) for ask in asks], 0.0
        for route in set(routes):
            burst = sum(may_be_one(route, other) for other in routes)
            times = [at for at, other in self.recent if may_be_one(route, other)]
            leaves = len(times) - max(self.most - burst, 0) - 1
            if leaves >= 0:
                wait = max(wait, times[leaves] + self.window + MARGIN - now)
        return wait

    def done(self, asks, now):
        self.recent += [(now, self.rule(ask)) for ask in asks]


# --- what the evidence has

# What a run asks of its environment, in its first line. Two that ask the same can share it.
ASKED = {
    "services": "other services",
    "env": "other variables",
    "flags": "other variables",
    "providers": "other providers",
    "chaos_providers": "a chaos provider",
    "sha": "another commit",
}


def lines_of(file):
    """The lines that are whole: the last one may be half written."""
    with open(file, encoding="utf-8", errors="replace") as lines:
        for line in lines:
            if line.strip():
                try:
                    line = json.loads(line)
                except ValueError:
                    return
                if isinstance(line, dict):
                    yield line


def asks_of(sent, urls):
    """The requests in what a line sent."""
    if isinstance(sent, list):
        return [ask for one in sent for ask in asks_of(one, urls)]
    if not isinstance(sent, dict) or not sent.get("method") or not sent.get("path"):
        return []
    service, provider = sent.get("service"), sent.get("provider")
    to = urls.get(service, f"service {service}") if service else f"provider {provider}"
    ask = {"to": to, "method": sent["method"].upper(), "path": sent["path"]}
    return [ask | {"persona": sent.get("persona"), "provider": not service}]


def lasting(value):
    """What was asked, without what is of one start: the process and the port of a provider."""
    if isinstance(value, list):
        return [lasting(one) for one in value]
    if isinstance(value, dict) and "script" in value:
        return {k: value[k] for k in ("name", "script") if k in value}
    return value


def read_run(file, login):
    """One run: its slot, how long each step took, and the moments at which it asks something."""
    slot, urls, steps, known, pids, asked, left = 0, {}, [], set(), {}, {}, None
    for line in lines_of(file):
        kind, sent = line.get("type"), line.get("sent")
        if kind == "environment":
            slot = (sent or {}).get("slot") or 0
            got = line.get("received") or {}
            urls = {k: v["url"] for k, v in got.items() if isinstance(v, dict) and v.get("url")}
            pids = {k: v["pid"] for k, v in got.items() if isinstance(v, dict) and v.get("pid")}
            asked = {k: lasting((sent or {}).get(k)) or None for k in ASKED}
            continue
        # What makes anabasis end the services after this run, whatever the next one asks.
        if kind == "clock":
            left = "the one before moved the clock"
        elif line.get("verdict") not in (None, "match"):
            left = left or "the one before did not pass"
        tries, every, slept = 1, 0.0, 0.0
        if kind == "sleep":
            slept = float((line.get("received") or {}).get("slept_ms") or 0)
        if kind == "wait_until" and isinstance(sent, dict):
            tries, every = sent.get("attempts") or 1, 1000.0 * (sent.get("interval_s") or 0)
            sent = sent.get("last_sent")
        asks = asks_of(sent, urls)
        turns = [asks] * tries if asks else []
        for persona in {ask["persona"] for ask in asks} - known - {None}:
            known.add(persona)
            if login:
                turns.insert(0, [asks[0] | {"method": login[0], "path": login[1], "provider": False}])
        steps.append(
            {
                "type": kind,
                # A part of a millisecond is cut off in the line.
                "took": float(line.get("duration_ms") or 0) + 0.5,
                "turns": turns,
                "naps": every * (tries - 1),
                "slept": slept,
                "tries": tries,
                "every": every,
                "passed": line.get("verdict") == "match",
            }
        )
    name = re.match(r"run-(\d{8}-\d{6})", file.parent.name)
    began = 1000.0 * calendar.timegm(time.strptime(name[1], "%Y%m%d-%H%M%S")) if name else None
    ended = file.stat().st_mtime_ns / 1e6
    took = sum(step["took"] for step in steps)
    # The time of the file is when its last step ended, unless the file was copied or packed, which
    # leaves whole seconds.
    is_own = began is not None and ended % 1000 and -1000 < ended - began - took < 120_000
    return {
        "name": file.parent.name,
        "slot": slot,
        "steps": steps,
        "took": took,
        "began": began,
        "ended": ended if is_own else None,
        "personas": len(known),
        "pids": pids,
        "asked": asked,
        "left": "the one before had a chaos provider" if asked.get("chaos_providers") else left,
        "spec": re.sub(r"^run-\d{8}-\d{6}-", "", file.parent.name),
    }


def read_folder(folder, login):
    """The runs of each slot, in the order in which they ran, and what the suite says of itself."""
    items, suites = {}, []
    for file in sorted(folder.rglob("suite.json")):
        try:
            suite = json.loads(file.read_text(encoding="utf-8", errors="replace"))
            suites.append(suite)
            for item in suite["items"]:
                if item.get("evidence"):
                    items[pathlib.PurePath(item["evidence"]).parent.name] = item
        except (ValueError, KeyError, TypeError):
            continue
    runs = {}
    for file in folder.rglob("steps.jsonl"):
        run = read_run(file, login)
        if run["steps"]:
            runs[run["name"]] = run
    lanes = collections.defaultdict(list)
    for run in sorted(runs.values(), key=lambda r: (r["began"] or 0, r["ended"] or 0, r["name"])):
        lanes[run["slot"]].append(run)
    for lane in lanes.values():
        for i, run in enumerate(lane):
            last = lane[i - 1] if i else None
            run["pause"] = pause(last, run, items) if last else 0.0
            # Another process answers for a service: it was started again.
            run["is_new"] = not last or run["pids"] != last["pids"]
            run["phases"] = (items.get(run["name"]) or {}).get("phases") or {}
            run["startup"] = run["phases"].get("startup_ms")
    return lanes, suites


def why_new(last, run):
    """Why a run could not go on with the services of the one before."""
    if not last:
        return "the first of a slot"
    if last["left"]:
        return last["left"]
    other = sorted({ASKED[k] for k in ASKED if run["asked"].get(k) != last["asked"].get(k)})
    if other:
        return "it asks for " + " and ".join(other)
    if last["spec"].rstrip("-0123456789") == run["spec"].rstrip("-0123456789"):
        return "the same spec again"
    return "not in the evidence (fresh_environment, a container, or a service that was not well)"


def pause(last, run, items):
    """From the last step of a run to the first one of the next, by the best clock there is."""
    if last["ended"] and run["ended"]:
        return max(run["ended"] - run["took"] - last["ended"], 0.0)
    items = [items.get(r["name"]) or {} for r in (last, run)]
    phases = [item.get("phases") for item in items]
    if all(phases):
        after = sum(phases[0].get(k) or 0 for k in ("teardown_ms", "probes_ms", "formal_ms"))
        before = (phases[1].get("startup_ms") or 0) + (phases[1].get("database_ms") or 0)
        # What the suite does around a run, and is of no phase.
        rest = max((items[1].get("duration_ms") or 0) - sum(v for v in phases[1].values() if isinstance(v, int)), 0)
        return float(after + before + rest)
    if last["began"] and run["began"]:
        return max(run["began"] - last["began"] - last["took"], 0.0)
    return 0.0


# --- the clock


def one_step(pace, step, now, answer):
    """Plays a step whose requests are each answered in `answer`: when it ends, and what it waited."""
    turns, waited, sent = step["turns"], 0.0, []
    nap = step["naps"] / max(len(turns) - 1, 1)
    for i, asks in enumerate(turns):
        wait = max(pace.wait(asks, now), 0.0)
        waited += wait
        sent.append((now + wait, asks))
        now += wait + answer
        pace.done(asks, now)
        if i + 1 < len(turns):
            now += nap
    return now, waited, sent


def play(runs, limit, rule, answers=None, kind=Pace):
    """Plays the runs of a slot. Without `answers` each step takes what it took, and what the service
    took comes out. With them a step takes the wait of this rule and those answers."""
    pace, now, waited, found, sent = kind(limit, rule), 0.0, 0.0, [], []
    for run in runs:
        now += run["pause"]
        for step in run["steps"]:
            if not step["turns"]:
                now += step["took"]
                continue
            if answers is None:
                low, high = 0.0, step["took"]
                for _ in range(24):
                    answer = (low + high) / 2
                    end, _, _ = one_step(pace.copy(), step, now, answer)
                    low, high = (answer, high) if end - now < step["took"] else (low, answer)
                answer = low
            else:
                answer = answers[len(found)]
            end, wait, asked = one_step(pace, step, now, answer)
            found.append(answer)
            waited += wait
            sent += asked
            now = max(end, now + step["took"]) if answers is None else end
    return waited, found, sent


def over_the_limit(sent, limit):
    """Requests that come when a route that could be theirs already took `max` within `per_ms`."""
    recent, count = collections.deque(), 0
    for at, asks in sent:
        while recent and at - recent[0][0] > limit[1]:
            recent.popleft()
        routes = [without_ids(ask) for ask in asks]
        # What one burst asks at once is the business of the spec.
        count += sum(sum(may_be_one(r, other) for _, other in recent) >= limit[0] for r in routes)
        recent.extend((at, route) for route in routes)
    return count


# --- the report


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("folders", nargs="+", type=pathlib.Path, metavar="FOLDER")
    parser.add_argument("--limit", required=True, help="MAX/PER_MS")
    parser.add_argument("--login", help="METHOD:PATH")
    parser.add_argument("--routes", type=pathlib.Path)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    most, window = args.limit.split("/")
    limit = (int(most), float(window))
    login = tuple(args.login.split(":", 1)) if args.login else None
    rules = {"today": (as_today, Pace)}
    if args.routes:
        given = [line.split()[-1] for line in args.routes.read_text().splitlines() if line.strip()]
        rules["routes_given_by_the_project"] = (with_routes(given), Pace)
    rules["careful_without_routes"] = (without_ids, CarefulPace)
    rules["best_possible"] = (without_ids, Pace)

    seconds = lambda ms: round(ms / 1000, 1)
    lanes, suites = [], []
    for folder in args.folders:
        found, said = read_folder(folder, login)
        lanes += found.values()
        suites += said
    waits, over, answers = collections.Counter(), collections.Counter(), []
    by_lane = []
    for lane in lanes:
        waited, took, _ = play(lane, limit, as_today)
        answers += took
        saved = {}
        for name, (rule, kind) in rules.items():
            wait, _, sent = play(lane, limit, rule, took, kind)
            waits[name] += wait
            # With the routes of the project nobody has to guess what may be one.
            if "routes_given" not in name:
                over[name] += over_the_limit(sent, limit)
            saved[name] = wait
        by_lane.append([len(lane), sum(r["took"] for r in lane), saved["today"], saved["best_possible"]])

    runs = [run for lane in lanes for run in lane]
    startups = lambda new: sorted(r["startup"] for r in runs if r["is_new"] == new and r["startup"] is not None)
    started = lambda some: f"{len(some)} runs, {seconds(sum(some))} s, median {statistics.median(some):.0f} ms" if some else "0 runs"
    around = lambda phase, some: started(sorted(r["phases"][phase] for r in some if phase in r["phases"]))
    kept = [run for run in runs if not run["is_new"]]
    reasons = collections.defaultdict(list)
    for lane in lanes:
        for last, run in zip([None, *lane], lane):
            if run["is_new"]:
                reasons[why_new(last, run)].append(run)
    steps = [step for run in runs for step in run["steps"]]
    asking = [step for step in steps if step["turns"]]
    turns = [turn for step in asking for turn in step["turns"]]
    kinds = sorted({step["type"] for step in steps}, key=str)
    of = lambda kind: [step for step in steps if step["type"] == kind]
    total = lambda some: sum(step["took"] for step in some)
    # What came true came between the last two looks: looking sooner can give back at most that gap.
    waits_for = of("wait_until")
    late = [step for step in waits_for if step["passed"] and step["tries"] > 1]
    tried = lambda low, high: sum(low <= step["tries"] <= high for step in waits_for)
    every = collections.Counter(step["every"] / 1000 for step in waits_for)
    each = sorted(a for a, step in zip(answers, asking) for _ in step["turns"])
    between = lambda low, high: sum(low <= a < high for a in each)
    overlaps = sum(
        bool(a["began"] and b["began"] and b["began"] + 2000 < a["began"] + a["took"])
        for lane in lanes
        for a, b in zip(lane, lane[1:])
    )
    report = {
        "read": {
            "folders": len(args.folders),
            "slots": len(lanes),
            "runs": len(runs),
            "runs_of_a_spec_seen_before": len(runs) - len({run["spec"] for run in runs}),
            "runs_whose_clock_is_the_file": sum(run["ended"] is not None for run in runs),
            "runs_that_overlap_in_a_slot": overlaps,
            "suites_with_a_report": len(suites),
        },
        "phases_s": {
            key.removesuffix("_ms"): seconds(sum(s.get("phase_totals", {}).get(key, 0) for s in suites))
            for key in sorted({k for s in suites for k in s.get("phase_totals", {}) if k.endswith("_ms")})
        },
        # What anabasis wrote down itself, from the version with `clear` on.
        "http_rate_limit": {
            key: sum(s.get("phase_totals", {}).get("http_rate_limit", {}).get(key, 0) for s in suites)
            for key in ("waits", "waited_ms", "cleared")
        },
        "startup": {
            "of_runs_that_start_a_service": started(startups(True)),
            "of_runs_that_keep_it": started(startups(False)),
            "providers_started": sum(len(run["asked"].get("providers") or []) for run in runs),
            "environments_asked_for": len({json.dumps(run["asked"], sort_keys=True) for run in runs}),
        },
        "database_and_teardown": {
            f"{name}, {what}": around(phase, some)
            for name, phase in (("database", "database_ms"), ("teardown", "teardown_ms"))
            for what, some in (
                ("a service was started", [run for run in runs if run["is_new"]]),
                ("kept, with a provider", [run for run in kept if run["asked"].get("providers")]),
                ("kept, without one", [run for run in kept if not run["asked"].get("providers")]),
            )
        },
        "why_a_service_was_started": {
            why: started(sorted(r["startup"] or 0 for r in some))
            for why, some in sorted(reasons.items(), key=lambda kv: -sum(r["startup"] or 0 for r in kv[1]))
        },
        "steps": {str(kind): f"{len(of(kind))} in {seconds(total(of(kind)))} s" for kind in kinds},
        "steps_s": {
            "all": seconds(total(steps)),
            "wait_for_the_limit": seconds(waits["today"]),
            "answers": seconds(sum(each)),
            "sleep": seconds(sum(step["slept"] for step in steps)),
            "between_tries_of_wait_until": seconds(sum(step["naps"] for step in steps)),
            "steps_that_ask_nothing": seconds(total(s for s in steps if not s["turns"] and not s["slept"])),
        },
        "wait_until": {
            "steps": len(waits_for),
            "true_at_the_first_look": tried(1, 1),
            "at_the_second": tried(2, 2),
            "at_the_third_to_fifth": tried(3, 5),
            "later": tried(6, 10**9),
            "never_true": sum(not step["passed"] for step in waits_for),
            "seconds_between_looks": {f"{k:g} s": f"{n} steps" for k, n in sorted(every.items())},
            "last_gaps_s": seconds(sum(step["every"] for step in late)),
            "sooner_looks_give_about_s": seconds(sum(step["every"] for step in late) / 2),
        },
        "requests": {
            "turns": len(turns),
            "to_a_provider": sum(all(ask["provider"] for ask in turn) for turn in turns),
            "first_uses_of_a_persona": sum(run["personas"] for run in runs),
        },
        "answers_ms": {
            "median": round(statistics.median(each), 1) if each else None,
            "p90": round(each[int(len(each) * 0.9)], 1) if each else None,
            "under_10": between(0, 10),
            "from_10_to_38": between(10, 38),
            "from_38_to_60": between(38, 60),
            "from_60_to_250": between(60, 250),
            "over_250": between(250, float("inf")),
        },
        "wait_by_rule": {
            name: {
                "wait_s": seconds(waits[name]),
                "less_s": seconds(waits["today"] - waits[name]),
                "might_be_refused": over.get(name, "none, if the list is right"),
            }
            for name in rules
        },
        "by_slot": {
            f"slot {i + 1}": f"{n} runs, steps {seconds(took)} s, waits {seconds(now)} s, at best {seconds(best)} s"
            for i, (n, took, now, best) in enumerate(by_lane)
        },
    }
    if args.json:
        print(json.dumps(report, indent=2))
        return
    for title, values in report.items():
        print(f"\n{title}" if title != "read" else title)
        for name, value in values.items():
            if isinstance(value, dict):
                value = ", ".join(f"{k} {v}" for k, v in value.items())
            print(f"  {name:<32}{'  ' if len(name) > 31 else ''}{value}")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:  # What it says could have a path or a value of the project.
        where = error.__traceback__
        while where.tb_next:
            where = where.tb_next
        sys.exit(f"it stopped: {type(error).__name__} at line {where.tb_lineno} of this script")
