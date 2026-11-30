# Output formats

What anabasis prints for machines, the version each one carries, the rule
for when a version goes up, and how a report maps to SARIF for code
scanning.

## Versions

Every JSON document anabasis prints opens with a field named after the
format; its value is the format's version.

| Format | Printed by | Field | Version |
|---|---|---|---|
| IR | `anabasis extract` | `ir` | 3 |
| check report | `anabasis check --format json` | `check` | 1 |
| conform report | `anabasis conform --format json` | `conform` | 1 |
| watch line | `anabasis watch --format json`, one per check | `watch` | 1 |

The IR's fields and its history (v0 to v3) are in [`ir.md`](ir.md). A
watch line holds a check report, which carries its own `check` field.
`tests/formats.rs` runs the binary and checks each field against this
table, so a bump that skips the table fails the tests.

## When a version goes up

By one, on any change to a format's shape that a reader of the previous
version could misread or fail on:

- a field added, removed or renamed (anywhere in the document);
- a field's type changed, or whether it may be absent;
- a value added to or removed from a closed set: verdicts, promise names,
  finding kinds, operations, trigger kinds, outcomes;
- a field whose meaning changes while its shape stays (a location that
  becomes 0-based, a count that starts counting something else).

The wording of free text (`why`, `what`, notes, reasons) is not part of the
shape and changes without a bump. Every bump is an entry in
[`CHANGELOG.md`](../CHANGELOG.md) naming the format, the old and new
version and what changed, and the table above changes in the same commit.

The rule is strict on purpose (an added field counts): the IR is compared
with hand-written files field by field and read with unknown fields denied,
and a reader should be able to trust that the same number means the same
shape.

## SARIF

`anabasis check --format sarif` prints one [SARIF
2.1.0](https://docs.oasis-open.org/sarif/sarif/v2.1.0/sarif-v2.1.0.html)
log with one run, for GitHub code scanning
(`github/codeql-action/upload-sarif`) or any other SARIF reader. It exits as
`check` does: 0 when every promise holds, 1 when one is violated, 2 on an
error. Its shape is SARIF's; what anabasis puts in it (rule ids, result
`properties`, the report in the run's `properties`) follows the rule above
under the `check` version.

| Report | SARIF |
|---|---|
| a built-in promise | a rule, id `terminal-is-final`, `transition-is-guarded`, ... |
| a user promise | a rule, id `promise/<name>` (the prefix keeps a user's name apart from the built-in ones) |
| a write that breaks a promise | an `error` result at the write's TypeScript line; the message lists every offending transition and how each one happens, step by step, and each transition is also a `codeFlow` (one thread flow, steps in order, each naming its run; the call path as the step's `stack`) |
| a write that constrains no status (`transition-is-guarded`) | an `error` result at the write |
| a status no run reaches, or one with no way out (`no-dead-state`) | an `error` result at the status in `prisma/schema.prisma` |
| a step that breaks a user promise | an `error` result at the step, with the promise's line as a related location and the counterexample in the message and a `codeFlow` |
| a not-covered entry | a `warning` result, rule `not-covered`, at its line |
| notes, unchanged entities (`--changed`) | the invocation's `toolExecutionNotifications`, and an entity's or promise's notes also in its results' messages |
| everything else (verdicts that hold or do not apply, states, runs, time, slice sizes) | the whole JSON report in `runs[0].properties.report` |

A counterexample's first step may have no place in the code (the row
already exists when nothing creates it): that step's location has a message
and no file.

Paths are relative to the root of the git repository holding the project
(`uriBaseId` `SRCROOT`, which `originalUriBaseIds` points at), so code
scanning finds the files when the project is a subdirectory; outside a git
repository they are relative to the project. Columns count characters
(`columnKind` `unicodeCodePoints`), as everywhere in anabasis.

`tests/sarif.rs` validates the log of every corpus project against the
official SARIF 2.1.0 schema (stored in `tests/fixtures`, from OASIS), and
checks that every location and every counterexample step of the JSON report
is in the log. The workflow `.github/workflows/sarif.yml` uploads the log of
a buggy corpus case on every pull request, so its violations show as
code-scanning alerts there.
