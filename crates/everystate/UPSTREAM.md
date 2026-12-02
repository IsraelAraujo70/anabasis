# everystate, vendored

This crate is the Rust source of [everystate](https://github.com/mattzcarey/everystate),
a TLA+ model checker, MIT license, copyright (c) 2026 Matt Carey (see `LICENSE`).

- Upstream tag: `v0.4.6`
- Upstream commit: `d29a5f40b0c0f05a664d0fda877342ef8fb05564`

anabasis calls it as a library (`crates/anabasis/src/check/run.rs`) instead of
running the `everystate` binary.

## Left out

- `test/` (upstream's test corpus, in TypeScript; part of it, such as
  `test/community/official`, carries other licenses), `bench/`, `scripts/`,
  `wasm/`, `examples/`, `skills/`, `docs/`, `bin/` and the npm package files.
- `lib/`: the TLA+ CommunityModules and TLAPS library modules upstream embeds
  in `src/bundled.rs`. anabasis's models extend only standard modules, which
  everystate implements natively.
- `src/main.rs`, the command-line binary, and its `mimalloc` allocator.
- The `cdylib` crate type (for WebAssembly) and the optional `sqlite` feature.

## Changed

Each change is marked with an `anabasis:` comment.

- `src/lib.rs`: every module is `#[rustfmt::skip]`, so that `cargo fmt --all`
  in this workspace leaves the code as upstream formats it.
- `src/bundled.rs`: the list of embedded modules is empty (see above).
- `src/intern.rs`, `src/par.rs`: the string table is per check instead of per
  process. String ids decide the order of values; with one table for the whole
  process, the order a run sees, and so which of several counterexamples of
  one length it finds, would depend on the runs before it in the process
  (`a_run_orders_strings_as_if_it_ran_alone` in anabasis's `check/run.rs`).
- `src/host.rs`, `src/eval.rs`, `src/value.rs`, `src/checker.rs`,
  `src/model.rs`: `Host::cancelled` stands in for killing the binary at the
  deadline. `eval::check_stack` asks it every 4096 calls and fails with
  `host::CANCELLED`; besides the evaluator's own calls, it is now called for
  every binding of a product of bounds (`for_bindings`) and every comparison of
  a set's sort (`sort_dedup`), the two steps that build the symmetry set of
  several interchangeable sets (the product of their factorials, 331,776
  functions for four sets of four). Building the model asks at every element
  while it closes the symmetry group; the one-worker search asks every 1024
  expanded states and stops with the status `cancelled`.

- `src/parser.rs`: prefix `SUBSET`, `UNION` and `DOMAIN` take SANY's
  precedence range, 10-13 (`tla2sany/configuration/ConfigConstants`), instead
  of the book's 8-8 and 9-9. Upstream rejected `UNION S \ T` with
  "Precedence conflict between ops UNION ... and \"; SANY and TLC read it as
  `(UNION S) \ T`, and likewise `SUBSET S \cup T` and `DOMAIN f .. n`. It now
  also rejects what SANY rejects and upstream accepted (as `SUBSET (S \X T)`):
  `SUBSET S \X T`, `DOMAIN f * 2`, `UNION S + 1` (#140,
  `prefix_set_operators_bind_tighter_than_a_set_operator_after_them` in
  anabasis's `check/run.rs`).

- `src/cli.rs`: a configuration file that is missing or does not parse
  exits 255, as in TLC 1.7.4, where it is a `ConfigFileException`; upstream
  exited 151, which TLC 1.7.4 gives only for a configuration that parses and
  names something the spec does not define. A configuration file that
  exists and cannot be read (no permission) stops the run the same way;
  upstream read it as empty and reported no error (#145,
  `a_configuration_that_does_not_parse_exits_255` in anabasis's
  `tests/tla.rs`).

- `src/stdlib.rs`: `SubSeq` of a string with bounds outside it fails as
  for a sequence, as in TLC 1.7.4; upstream clamped them and went on (#145,
  `a_substring_out_of_bounds_is_an_error_as_in_tlc` in anabasis's
  `tests/tla.rs`).

## Updating

Copy upstream's `src/` (without `main.rs`) over this one at the new tag, keep
the changes above, and update the tag and commit here.
