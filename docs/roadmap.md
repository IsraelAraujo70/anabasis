# Roadmap

Where anabasis goes after M4. The milestones M0 to M5 and their acceptance
tests are in [`plan.md`](plan.md); this file orders what comes next and why.
Each phase ends with an automated check or a measurable result, as in the
plan: do not start the next phase with the previous one red.

The order follows the risks in `plan.md`: first close v1 and prove the
contract on real code (risks 1 and 2), then make it easy to adopt, then
scale (risk 3), then widen the scope (risk 4) only with corpus cases.

## Now: v0.5, close v1 (M5, trace conformance)

Status: not started (the `m5-conform` branch has no commits yet).

- Instrument the corpus integration tests so each run writes a JSONL trace
  of the database statements per process.
- Map the trace onto the variables and actions of the generated model.
- Run `everystate conform` on every corpus scenario, buggy and fixed.

Done when: every Postgres scenario of the nine corpus cases conforms to its
extracted model, in CI, and a deliberately broken model (a dropped
transition) fails conformance in a test.

## Next: v0.6, first contact with real code

The corpus is written by us. The biggest open question is how many false
alarms and how much "not covered" anabasis gives on a backend it has never
seen.

- Pick 3 to 5 public NestJS + Prisma projects with status enums (MIT or
  similar), run `extract` and `check`, and record per project: entities,
  not-covered entries, verdicts, time, states.
- Triage each finding: real bug, false alarm, or unsupported pattern.
- Each unsupported pattern worth covering becomes a corpus case first (the
  rule in `plan.md`), then extractor work.
- Report real bugs upstream only after a person confirms them.

Done when: a public report (`docs/field-report.md`) with those numbers
exists, and the false-alarm rate on those projects is known and below a
target we set from the first run.

## v1.0, easy to adopt

- Distribution: prebuilt binaries per platform on GitHub Releases,
  `cargo install anabasis`, and an npm wrapper (the users are TypeScript
  teams), with everystate pinned or bundled.
- A GitHub Action that runs `check --changed origin/main` on pull requests,
  and `--format sarif` so violations show as code-scanning annotations on
  the right TypeScript line.
- A quickstart: from `anabasis init` to the first verdict on your own
  project in under 10 minutes, tested in CI against a sample project.
- Stable formats: version the IR and the JSON report, with a changelog.
- Contributor path: `CONTRIBUTING.md` ("a new pattern enters with a corpus
  case"), issue templates for "unsupported pattern" and "false alarm",
  labels, and a few `good first issue` items.

Done when: a person outside the project installs it, adds the Action and
gets a verdict on their repository without help, and the release is tagged
`v1.0.0`.

## v1.x, the outside world and scale

- Declared assumptions for providers, queues and webhooks ("may arrive
  twice", "out of order", "answers A, B or nothing"), written in
  `anabasis.promises.ts` next to the promises.
- State explosion: symmetry between concurrent runs, and a report that says
  where the state space grew when a check gets slow.
- Counterexample-guided refinement (CEGAR): when a violation depends on a
  value outside the declared range or a dropped filter, refine instead of
  raising a false alarm.

Done when: each item has its corpus case and the corpus stays at zero false
alarms with the same verdicts on everystate and TLC.

## v2, beyond v1 scope

Each needs a corpus case and its own plan before work starts.

- Refinement against a spec of intent: a person writes a small spec; the
  checker proves every behaviour of the extracted model is allowed by it.
- Liveness promises ("a PENDING payment is eventually settled or failed").
- Other ORMs (TypeORM, Drizzle) and frameworks (Express, Fastify), behind
  the same IR.

## Open questions for the maintainer

- Release target for v1.0 and how much time per week goes into the project.
- Is first contact with real code (v0.6) before or after distribution
  (v1.0)? This draft puts it first, because a release with many false alarms
  costs more trust than a late release.
- Should everystate be bundled, or stay a separate install with a pinned
  version?
