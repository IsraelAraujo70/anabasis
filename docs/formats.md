# Output formats

What anabasis prints for machines, the version each one carries, the rule
for when a version goes up, and how a report maps to SARIF for code
scanning.

## Versions

Every JSON document anabasis prints opens with a field named after the
format; its value is the format's version.

| Format | Printed by | Field | Version |
|---|---|---|---|
| IR | `anabasis extract` | `ir` | 5 |
| check report | `anabasis check --format json` | `check` | 2 |
| conform report | `anabasis conform --format json` | `conform` | 1 |
| watch line | `anabasis watch --format json`, one per check | `watch` | 1 |

The IR's fields and its history (v0 to v5) are in [`ir.md`](ir.md). A
watch line holds a check report, which carries its own `check` field.
`tests/formats.rs` runs the binary and checks each field against this
table, so a bump that skips the table fails the tests. It also pins each
format's shape for its version: every key path of real outputs (arrays
collapsed) in `tests/fixtures/formats/<field>-v<version>.keys`. A field
added, removed or renamed fails that test until the version goes up and
the new shape is pinned (`ANABASIS_UPDATE_KEYS=1 cargo test --test
formats`).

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
error. `--changed` or `--entity` with `--format sarif` is an error (exit
2): the entities left unchecked would have no results, and code scanning would
close their alerts as fixed. Its shape is SARIF's; what anabasis puts in it (rule ids, result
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
| a note on an entity or a user promise (a row that may start in any state, a value that left the range) | a `note` result, rule `caveat`, at the entity's status field in `schema.prisma` or at the promise, so code scanning shows it even when every promise holds; also in the messages of that entity's or promise's results, and in the notifications |
| notes about the run, where the paths start | the invocation's `toolExecutionNotifications` |
| everything else (verdicts that hold or do not apply, states, runs, time, slice sizes) | the whole JSON report in `runs[0].properties.report` |

A counterexample's first step may have no place in the code (the row
already exists when nothing creates it): code scanning rejects a thread
flow step without a file, so that step sits at the entity's status field in
`schema.prisma` (at the promise, for a user promise), with its message
saying what it is.

Paths are relative to the root of the git repository holding the project
(`uriBaseId` `SRCROOT`, which `originalUriBaseIds` points at), so code
scanning finds the files when the project is a subdirectory; in a
submodule, the root of its outermost superproject. Paths are
percent-encoded (a space is `%20`). Outside a git repository they are
relative to the project, and a notification says so; git failing for any
other reason (a repository it refuses to read, such as one owned by another
user in a container) is an error, not paths quietly relative to the
project. Columns count characters
(`columnKind` `unicodeCodePoints`), as everywhere in anabasis.

`tests/sarif.rs` validates the log of every corpus project against the
official SARIF 2.1.0 schema (stored in `tests/fixtures`, from OASIS), and
checks that every location, counterexample step and note of the JSON report
is in the log. The workflow `.github/workflows/sarif.yml` uploads, on every
pull request from this repository, the logs of three buggy corpus cases
(02 built-in promises, 06 a not-covered entry, 09 user promises and
caveats) and of `tests/fixtures/sarif-no-create` (a counterexample starting
with no place in the code). Code scanning annotates a pull request only on
the lines it changes; elsewhere the alerts are listed under the analysis.
