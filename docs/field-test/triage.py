"""Joins the findings of a field-test run (findings.py) with judgments.tsv
into triage.tsv, and fails when a finding on modeled code has no judgment:
every finding gets a class.

- A finding at a havoc is an unsupported pattern, named by the havoc's
  reason (what anabasis lists as not covered there).
- Any other finding takes the class judgments.tsv gives its location and
  promise (or its location, for every promise): bug, intended (a false
  alarm the code means, or a harmless one) or model (a false alarm the
  abstraction made).

usage: python3 -I triage.py FINDINGS.tsv JUDGMENTS.tsv > triage.tsv
"""
import csv
import re
import sys

PATTERNS = [
    ("`@Mutation` method", "GraphQL resolver (`@Mutation`, `@Query`, `@ResolveField`, `@Subscription`) not read as an entry point"),
    ("`@Query` method", "GraphQL resolver (`@Mutation`, `@Query`, `@ResolveField`, `@Subscription`) not read as an entry point"),
    ("`@ResolveField` method", "GraphQL resolver (`@Mutation`, `@Query`, `@ResolveField`, `@Subscription`) not read as an entry point"),
    ("`@Subscription` method", "GraphQL resolver (`@Mutation`, `@Query`, `@ResolveField`, `@Subscription`) not read as an entry point"),
    ("does not treat it as an entry point", "other decorator or lifecycle hook not read as an entry point (`@StripeWebhookHandler`, `onModuleInit`)"),
    ("no recognized entry point reaches", "write no entry point reaches (seeds, scripts, unread entry points)"),
    ("module-level code", "module-level code (scripts, seeds, client setup)"),
    ("status the extractor cannot evaluate", "status the extractor cannot evaluate"),
    ("the write may set any", "status the extractor cannot evaluate"),
    ("may write related", "opaque nested write (data the extractor cannot see into)"),
    ("relation input", "opaque nested write (data the extractor cannot see into)"),
    ("nested write", "nested write into a tracked model"),
    ("not awaited", "database work not awaited"),
    ("try/catch", "try/catch around database work"),
    ("passes database access", "client handed to code the extractor cannot read"),
    ("batch", "batch $transaction([...])"),
    ("run concurrently", "Promise.all over database work"),
    ("chosen at run time", "code chosen at run time"),
    ("which client runs it", "client the extractor cannot identify"),
    ("cannot identify", "client the extractor cannot identify"),
    ("injected", "injected interface"),
    ("raw SQL", "raw SQL"),
    ("deleting", "delete / deleteMany"),
    ("is not modeled", "other model method (createMany, ...)"),
    ("loop", "loop the extractor does not model"),
    ("started inside another transaction", "transaction inside a transaction"),
    ("outside the transaction", "statement outside its transaction"),
]


def pattern(why):
    for key, name in PATTERNS:
        if key in why:
            return name
    return "other: " + why[:80]


def main():
    judged = {}
    for row in open(sys.argv[2]):
        if row.startswith("#") or not row.strip():
            continue
        project, at, promise, cls, why = row.rstrip("\n").split("\t")
        judged[(project, at, promise)] = (cls, why)
    out = csv.writer(sys.stdout, delimiter="\t", lineterminator="\n")
    out.writerow(["project", "source", "entity", "promise", "at", "site", "class", "pattern or why"])
    missing = []
    rows = list(csv.DictReader(open(sys.argv[1]), delimiter="\t"))
    for r in rows:
        if r["site"] == "havoc":
            first = r["uncovered"].split(" | ")[0]
            cls, why = "unsupported", pattern(first)
        elif (r["project"], r["at"], r["promise"]) in judged:
            cls, why = judged[(r["project"], r["at"], r["promise"])]
        elif (r["project"], r["at"], "*") in judged:
            cls, why = judged[(r["project"], r["at"], "*")]
        else:
            missing.append(r)
            continue
        out.writerow([r["project"], r["source"], r["entity"], r["promise"], r["at"], r["site"], cls, why])
    if missing:
        for r in missing:
            print(f"untriaged: {r['project']} {r['source']} {r['entity']} {r['promise']} {r['at']} ({r['site']})", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
