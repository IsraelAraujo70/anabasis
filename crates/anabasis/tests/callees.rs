//! A call whose callee the code picks at run time among targets it names
//! (#66): the IR runs each target as an alternative ("A or B"), not
//! "anything may happen". `tests/fixtures/callees` has one entry point per
//! rule, and each test gives that entry point's whole IR body, written by
//! hand. Each was seen failing with its rule broken. What must stay havoc is
//! in `tests/fixtures/unrecognized` (`runtime-callee.controller.ts`).

use std::path::{Path, PathBuf};

use anabasis::check::Checker;
use serde_json::{Value, json};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/callees")
}

/// The IR body of the entry point `JobsController.<method>`.
fn body(method: &str) -> Value {
    let ir = anabasis::extract(&fixture()).unwrap_or_else(|e| panic!("{e:?}"));
    let ir = serde_json::to_value(ir).expect("the IR serializes");
    let id = format!("JobsController.{method}");
    ir["processes"]
        .as_array()
        .expect("processes")
        .iter()
        .find(|p| p["id"] == id.as_str())
        .unwrap_or_else(|| panic!("no process {id}"))["body"]
        .clone()
}

/// The write a worker or a finisher makes: RUNNING -> `to`, by id.
fn finish(to: &str, at: &str, via: &str) -> Value {
    json!({
        "op": "write", "entity": "Job", "row": {"id": "id"}, "where": {"in": ["RUNNING"]},
        "to": to, "on_no_match": "noop", "at": at, "via": [via]
    })
}

const DONE_WORKER: &str = "src/workers.ts:9:12";
const FAIL_WORKER: &str = "src/workers.ts:18:12";

fn alternatives(at: &str, then: Vec<Value>, otherwise: Vec<Value>) -> Value {
    json!({"op": "if", "cond": "opaque", "at": at, "then": then, "else": otherwise})
}

#[test]
fn a_ternary_between_two_services_runs_each_as_an_alternative() {
    let call = "src/jobs.controller.ts:18:12";
    assert_eq!(
        body("ternary"),
        json!([alternatives(
            call,
            vec![finish("DONE", DONE_WORKER, call)],
            vec![finish("FAILED", FAIL_WORKER, call)],
        )])
    );
}

/// `workerOf` returns the fail worker or `undefined`; the fallback replaces
/// `undefined` with the done worker, so no alternative is `undefined`.
#[test]
fn a_fallback_replaces_the_nullish_alternatives_of_its_left_side() {
    for (method, line) in [("coalesce", 23), ("or", 28)] {
        let call = format!("src/jobs.controller.ts:{line}:12");
        assert_eq!(
            body(method),
            json!([alternatives(
                &call,
                vec![finish("FAILED", FAIL_WORKER, &call)],
                vec![finish("DONE", DONE_WORKER, &call)],
            )]),
            "{method}"
        );
    }
}

/// A factory with no `default`: a kind it lacks returns `undefined`, and the
/// call on it throws instead of being any code. An optional call earlier in
/// a chain could skip it, so the IR keeps the path that goes on too.
#[test]
fn a_factory_returns_every_value_it_may_return_and_undefined_throws() {
    let call = "src/jobs.controller.ts:33:11";
    assert_eq!(
        body("factory"),
        json!([
            alternatives(
                call,
                vec![finish("DONE", DONE_WORKER, call)],
                vec![alternatives(
                    call,
                    vec![finish("FAILED", FAIL_WORKER, call)],
                    // It throws at once; or nothing runs (an optional chain may skip
                    // it); or the arguments (none here) run and it throws.
                    vec![json!({"op": "if", "cond": "opaque", "at": call,
                                "then": [{"op": "throw", "at": call}],
                                "else": [{"op": "if", "cond": "opaque", "at": call,
                                          "then": [{"op": "throw", "at": call}]}]})],
                )],
            ),
            create("src/jobs.controller.ts:34:11"),
        ])
    );
}

/// A constant table of strategy objects, looked up by an input: the rest of
/// the block is split on the key, each strategy runs in its branch, and a
/// kind the table lacks throws on the method call (the create after it is
/// dead there, as after any `throw`: the run ends at the throw).
#[test]
fn a_table_of_strategies_runs_the_strategy_of_each_key() {
    let lookup = "src/jobs.controller.ts:39:22";
    let call = "src/jobs.controller.ts:40:11";
    let then = "src/jobs.controller.ts:41:11";
    assert_eq!(
        body("table"),
        json!([alternatives(
            lookup,
            vec![finish("DONE", "src/finishers.ts:5:12", call), create(then)],
            vec![alternatives(
                lookup,
                vec![
                    finish("FAILED", "src/finishers.ts:11:12", call),
                    create(then)
                ],
                vec![json!({"op": "throw", "at": call}), create(then)],
            )],
        )])
    );
}

/// The write `start` makes before the call it is an argument of.
fn start(via: &str) -> Value {
    json!({
        "op": "write", "entity": "Job", "row": {"id": "id"}, "where": {"in": ["QUEUED"]},
        "to": "RUNNING", "on_no_match": "noop", "at": "src/jobs.controller.ts:57:12", "via": [via]
    })
}

/// A callee that may be `undefined` (a factory of functions with no
/// `default`): the arguments run, then the call throws. The throw is the
/// run's last step outside a transaction, so it is pruned like any such
/// throw; what stays is that `start` ran. Each returned runner captures
/// `id` from `runnerOf` in its lexical environment (#66).
#[test]
fn a_nullish_callee_throws_after_its_arguments_run() {
    let call = "src/jobs.controller.ts:47:11";
    let started = start("src/jobs.controller.ts:47:21");
    let runner = |to: &str, worker: &str, line: u32| {
        json!({
            "op": "write", "entity": "Job", "row": {"id": "id"}, "where": {"in": ["RUNNING"]},
            "to": to, "on_no_match": "noop", "at": worker,
            "via": ["src/jobs.controller.ts:46:17", format!("src/jobs.controller.ts:{line}:39")]
        })
    };
    assert_eq!(
        body("callee"),
        json!([alternatives(
            call,
            vec![started.clone(), runner("DONE", DONE_WORKER, 64)],
            vec![alternatives(
                call,
                vec![started.clone(), runner("FAILED", FAIL_WORKER, 66)],
                // Nothing runs (an optional chain skips it), or `start`
                // runs and the call throws (pruned: the run's last step).
                vec![json!({"op": "if", "cond": "opaque", "at": call,
                            "then": [{"op": "if", "cond": "opaque", "at": call, "then": [started]}]})],
            )],
        )])
    );
}

/// A method call on a key the table lacks: when the key finds a built-in
/// function, its arguments run before the call of the method it lacks
/// throws; when it finds nothing, reading the method throws first. (The
/// strategies get `start`'s result as the id: `"?"`; the final throw is
/// pruned as above.)
#[test]
fn a_method_call_on_a_missing_key_may_run_its_arguments_then_throws() {
    let lookup = "src/jobs.controller.ts:52:22";
    let call = "src/jobs.controller.ts:53:11";
    let started = start("src/jobs.controller.ts:53:46");
    let finish_any = |to: &str, at: &str| {
        json!({
            "op": "write", "entity": "Job", "row": {"id": "?"}, "where": {"in": ["RUNNING"]},
            "to": to, "on_no_match": "noop", "at": at, "via": [call]
        })
    };
    assert_eq!(
        body("missing"),
        json!([alternatives(
            lookup,
            vec![started.clone(), finish_any("DONE", "src/finishers.ts:5:12")],
            vec![alternatives(
                lookup,
                vec![
                    started.clone(),
                    finish_any("FAILED", "src/finishers.ts:11:12")
                ],
                vec![json!({"op": "if", "cond": "opaque", "at": call, "then": [started]})],
            )],
        )])
    );
}

fn create(at: &str) -> Value {
    json!({"op": "create", "entity": "Job", "status": {"default": true}, "at": at})
}

/// Building the table runs nothing: it is not module code that reaches the
/// database, and nothing in the fixture is left out.
#[test]
fn nothing_in_the_fixture_is_uncovered() {
    let ir = anabasis::extract(&fixture()).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(ir.uncovered.is_empty(), "{:#?}", ir.uncovered);
}

/// Each call site counts once. Seven reach several targets: the five calls
/// on a value chosen at run time and the two on a strategy. Eight reach one:
/// `workerOf` (twice), `exhaustive`, `runnerOf`, `start` (twice), and the
/// worker each runner calls.
#[test]
fn the_report_counts_calls_by_how_many_targets_they_reach() {
    let report = anabasis::check_project(&fixture(), Checker::everystate(), None)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let calls = serde_json::to_value(report.calls).expect("serializes");
    assert_eq!(calls, json!({"one": 8, "several": 7, "havoc": 0}));
}

/// Whether some path through `ops` reaches an operation `hit` accepts
/// before a `throw` ends it.
fn reaches(ops: &[Value], hit: &dyn Fn(&Value) -> bool) -> bool {
    // The paths through `ops` from `i` on.
    fn go(ops: &[Value], i: usize, hit: &dyn Fn(&Value) -> bool) -> bool {
        let Some(op) = ops.get(i) else { return false };
        if hit(op) {
            return true;
        }
        match op["op"].as_str() {
            Some("throw") => false,
            Some("if") => {
                let branch = |key: &str| {
                    let mut path: Vec<Value> = op[key].as_array().cloned().unwrap_or_default();
                    path.extend(ops[i + 1..].iter().cloned());
                    go(&path, 0, hit)
                };
                branch("then") || branch("else")
            }
            Some("transaction" | "block") => {
                let mut path: Vec<Value> = op["body"].as_array().cloned().unwrap_or_default();
                path.extend(ops[i + 1..].iter().cloned());
                go(&path, 0, hit)
            }
            _ => go(ops, i + 1, hit),
        }
    }
    go(ops, 0, hit)
}

/// Each entry point of `tests/fixtures/callees-review` reaches its write
/// (or a havoc, where the callee is not followed) on some path that throws
/// nowhere before it: in JS the write runs. Each was a false pass of the
/// first review round (#66): an optional chain, a default parameter, a set
/// nested in an object something changes, a `return` in a loop the
/// extractor does not model, a method `Object.prototype` gives, a table
/// with a `__proto__`, an `@Optional()` dependency. The second round's
/// shapes (a default for an optional chain's value, an object literal whose
/// method reads `this`, a `__proto__` holding closures, a written optional
/// dependency, a set nested in a set) were collapsed to havoc or to the
/// fallback kept.
#[test]
fn every_review_shape_reaches_the_write_that_runs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/callees-review");
    let ir = anabasis::extract(&root).unwrap_or_else(|e| panic!("{e:?}"));
    let ir = serde_json::to_value(ir).expect("the IR serializes");
    let write = |at: &'static str| {
        move |op: &Value| op["op"] == "havoc" || (op["op"] == "write" && op["at"] == at)
    };
    let start = "src/review.controller.ts:222:12";
    let shapes = [
        ("chain", start),
        ("withDefault", start),
        ("nested", start),
        ("loop", start),
        ("protoMethod", start),
        ("protoTable", "src/review.controller.ts:57:12"),
        ("optional", start),
        // Round 2: collapsed to what they were before #66 (a havoc, or the
        // fallback kept), each with the write reachable.
        ("defaultOfOptional", start),
        ("literalThis", start),
        ("protoClosure", start),
        ("nestedSet", start),
        ("aliasedOptional", start),
    ];
    let mut failures = Vec::new();
    for (method, at) in shapes {
        let id = format!("ReviewController.{method}");
        let process = ir["processes"]
            .as_array()
            .expect("processes")
            .iter()
            .find(|p| p["id"] == id.as_str())
            .unwrap_or_else(|| panic!("no process {id}"));
        let body = process["body"].as_array().cloned().unwrap_or_default();
        if !reaches(&body, &write(at)) {
            failures.push(format!(
                "{id}: {}",
                serde_json::to_string(&body).unwrap_or_default()
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    // The default replaces the `undefined` the caller passed: `guard()`
    // never calls `undefined`.
    let text = serde_json::to_string(&ir).expect("serializes");
    assert!(
        !text.contains(r#"{"op":"throw","at":"src/review.controller.ts:25:3""#),
        "runGuard calls an `undefined` guard: {text}"
    );
}

fn di_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/callees-di")
}

fn di_body(method: &str) -> Value {
    let ir = anabasis::extract(&di_fixture()).unwrap_or_else(|e| panic!("{e:?}"));
    let ir = serde_json::to_value(ir).expect("the IR serializes");
    let id = format!("DiController.{method}");
    ir["processes"]
        .as_array()
        .expect("processes")
        .iter()
        .find(|p| p["id"] == id.as_str())
        .unwrap_or_else(|| panic!("no process {id}"))["body"]
        .clone()
}

fn di_write(to: &str, at: &str, via: &[&str]) -> Value {
    json!({
        "op": "write", "entity": "Job", "row": {"id": "id"}, "where": {"in": ["RUNNING"]},
        "to": to, "on_no_match": "noop", "at": at, "via": via
    })
}

/// Custom `Symbol` token provided in an inner module, re-exported through a
/// middle module, and injected via `@Inject(SYMBOL_WORKER)` against an
/// interface type; `@Global()` PrismaModule supplies `PrismaService`.
#[test]
fn di_symbol_token_resolves_through_reexported_and_global_modules() {
    assert_eq!(
        di_body("symbolToken"),
        json!([di_write(
            "DONE",
            "src/workers.ts:12:12",
            &["src/di.controller.ts:28:12"]
        )])
    );
}

/// `useExisting` resolves its target token in the module that declares the
/// alias (`InfraModule` binds `'INNER'` to `FailWorker`), even though
/// `DiModule` rebinds `'INNER'` to `DoneWorker`.
#[test]
fn di_use_existing_resolves_target_in_declaring_module() {
    assert_eq!(
        di_body("aliasToken"),
        json!([di_write(
            "FAILED",
            "src/workers.ts:23:12",
            &["src/di.controller.ts:33:12"]
        )])
    );
}

/// An abstract class parameter resolved through `{ provide: AbstractWorker,
/// useClass: DoneWorker }` in the module graph.
#[test]
fn di_abstract_class_resolves_to_bound_use_class() {
    assert_eq!(
        di_body("abstractClass"),
        json!([di_write(
            "DONE",
            "src/workers.ts:12:12",
            &["src/di.controller.ts:38:12"]
        )])
    );
}

/// `useValue` holding a safe `new ValueDoneWorker(sharedPrisma)` instance.
#[test]
fn di_use_value_resolves_safe_instance() {
    assert_eq!(
        di_body("valueInstance"),
        json!([di_write(
            "DONE",
            "src/workers.ts:31:12",
            &["src/di.controller.ts:43:12"]
        )])
    );
}

/// `useFactory` injecting `PrismaService` and returning `new FactoryDoneWorker(prisma)`.
#[test]
fn di_use_factory_resolves_constructed_instance() {
    assert_eq!(
        di_body("factoryNew"),
        json!([di_write(
            "DONE",
            "src/workers.ts:39:12",
            &["src/di.controller.ts:48:12"]
        )])
    );
}

/// `useFactory` branching between two injected concrete services produces a
/// `OneOf` alternative in the IR.
#[test]
fn di_use_factory_ternary_runs_each_injected_service_as_alternative() {
    let call = "src/di.controller.ts:53:12";
    assert_eq!(
        di_body("factoryChoice"),
        json!([alternatives(
            call,
            vec![di_write("FAILED", "src/workers.ts:23:12", &[call])],
            vec![di_write("DONE", "src/workers.ts:12:12", &[call])],
        )])
    );
}

/// `useFactory` returning a closure that captures an injected service.
#[test]
fn di_use_factory_resolves_returned_closure() {
    assert_eq!(
        di_body("factoryClosure"),
        json!([di_write(
            "DONE",
            "src/workers.ts:12:12",
            &["src/di.controller.ts:58:12", "src/di.module.ts:41:57"]
        )])
    );
}

#[test]
fn di_fixture_has_no_uncovered_and_counts_calls() {
    let ir = anabasis::extract(&di_fixture()).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(ir.uncovered.is_empty(), "{:#?}", ir.uncovered);
    let report = anabasis::check_project(&di_fixture(), Checker::everystate(), None)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let calls = serde_json::to_value(report.calls).expect("serializes");
    assert_eq!(calls, json!({"one": 7, "several": 1, "havoc": 0}));
}

fn callbacks_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/callees-callbacks")
}

fn callbacks_body(method: &str) -> Value {
    let ir = anabasis::extract(&callbacks_fixture()).unwrap_or_else(|e| panic!("{e:?}"));
    let ir = serde_json::to_value(ir).expect("the IR serializes");
    let id = format!("CallbacksController.{method}");
    ir["processes"]
        .as_array()
        .expect("processes")
        .iter()
        .find(|p| p["id"] == id.as_str())
        .unwrap_or_else(|| panic!("no process {id}"))["body"]
        .clone()
}

/// Inline arrow callback passed to a helper that executes it inside `$transaction`.
#[test]
fn callback_inline_arrow_runs_inside_helper_transaction() {
    assert_eq!(
        callbacks_body("inlineCallback"),
        json!([{
            "op": "transaction",
            "isolation": "read_committed",
            "at": "src/worker.helper.ts:30:12",
            "via": ["src/callbacks.controller.ts:14:12"],
            "body": [{
                "op": "write", "entity": "Job", "row": {"id": "id"}, "where": {"in": ["RUNNING"]},
                "to": "DONE", "on_no_match": "noop", "at": "src/callbacks.controller.ts:15:7"
            }]
        }])
    );
}

/// A closure returned from `makeHandler(this.done, id)` captures both the
/// service and `id` in its lexical environment and runs when passed to `invoke`.
#[test]
fn callback_captured_closure_retains_lexical_environment() {
    assert_eq!(
        callbacks_body("capturedClosure"),
        json!([di_write(
            "DONE",
            "src/worker.helper.ts:10:12",
            &[
                "src/callbacks.controller.ts:21:21",
                "src/worker.helper.ts:58:16"
            ]
        )])
    );
}

/// A ternary-selected callback passed to a helper runs each candidate as an
/// alternative inside the helper's transaction.
#[test]
fn callback_chosen_at_runtime_runs_each_alternative() {
    let call = "src/worker.helper.ts:31:13";
    let entry = "src/callbacks.controller.ts:30:12";
    assert_eq!(
        callbacks_body("chosenCallback"),
        json!([{
            "op": "transaction",
            "isolation": "read_committed",
            "at": "src/worker.helper.ts:30:12",
            "via": [entry],
            "body": [{
                "op": "if",
                "cond": "opaque",
                "at": call,
                "via": [entry],
                "then": [di_write(
                    "DONE",
                    "src/worker.helper.ts:14:12",
                    &["src/callbacks.controller.ts:28:71"]
                )],
                "else": [di_write(
                    "FAILED",
                    "src/worker.helper.ts:21:12",
                    &["src/callbacks.controller.ts:29:71"]
                )],
            }]
        }])
    );
}

/// `fn.bind(this.done)` invoked via `handler.call(null, id)` preserves the
/// bound receiver instead of replacing it with `null`.
#[test]
fn callback_bound_method_keeps_bound_receiver_under_call() {
    assert_eq!(
        callbacks_body("boundAndCall"),
        json!([di_write(
            "DONE",
            "src/worker.helper.ts:10:12",
            &[
                "src/callbacks.controller.ts:36:12",
                "src/worker.helper.ts:40:12"
            ]
        )])
    );
}

/// Closed options object carrying a `this`-free callback property (`{ onRun }`).
#[test]
fn callback_on_closed_options_object_runs_without_escaping() {
    assert_eq!(
        callbacks_body("optionsCallback"),
        json!([{
            "op": "transaction",
            "isolation": "read_committed",
            "at": "src/worker.helper.ts:47:12",
            "via": ["src/callbacks.controller.ts:41:12"],
            "body": [{
                "op": "write", "entity": "Job", "row": {"id": "id"}, "where": {"in": ["RUNNING"]},
                "to": "DONE", "on_no_match": "noop", "at": "src/callbacks.controller.ts:43:9"
            }]
        }])
    );
}

/// Callback passed through a known tuple spread `helper.runDirect(...args)`.
#[test]
fn callback_passed_through_known_spread_is_resolved() {
    assert_eq!(
        callbacks_body("spreadCallback"),
        json!([di_write(
            "DONE",
            "src/worker.helper.ts:10:12",
            &["src/callbacks.controller.ts:51:26"]
        )])
    );
}

#[test]
fn callbacks_fixture_has_no_uncovered_and_counts_calls() {
    let ir = anabasis::extract(&callbacks_fixture()).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(ir.uncovered.is_empty(), "{:#?}", ir.uncovered);
    let report = anabasis::check_project(&callbacks_fixture(), Checker::everystate(), None)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let calls = serde_json::to_value(report.calls).expect("serializes");
    assert_eq!(calls, json!({"one": 15, "several": 1, "havoc": 0}));
}

/// Every Round 1 soundness counterexample (#66 DI + callbacks) must reach its
/// DB write or emit `havoc` (never a false pass), and module-load taint
/// bypasses (destructured param default in `new`, inherited setter, `@Module`
/// getter) must appear in `uncovered`.
#[test]
fn every_di_and_callback_review_shape_reaches_the_write_that_runs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/callees-di-review");
    let ir = anabasis::extract(&root).unwrap_or_else(|e| panic!("{e:?}"));
    let ir = serde_json::to_value(ir).expect("the IR serializes");
    let write = |at: &'static str| {
        move |op: &Value| op["op"] == "havoc" || (op["op"] == "write" && op["at"] == at)
    };
    let evil_write = "src/review.controller.ts:18:12";
    let shapes = [
        ("nestedNewUseValue", evil_write),
        ("diObjectAddedProp", evil_write),
        ("diObjectExternalMut", evil_write),
        ("factoryLogicalOrFalsy", evil_write),
        ("opaqueInterfaceWithNoop", evil_write),
        ("optionalOverBudget", evil_write),
        ("hoistedFunctionDecl", evil_write),
        ("closureChainSameAst", evil_write),
        ("instanceFieldCachePoison", evil_write),
        ("argAfterUnknownSpread", evil_write),
        ("bindUnknownSpread", evil_write),
        ("ctorParamFnType", evil_write),
        ("singleTokenReexport", evil_write),
        // Round 2 collapses:
        ("r2LateBoundArrow", evil_write),
        ("r2ArrowCapturingHoisted", evil_write),
        ("r2LoopContainer", evil_write),
        ("r2LateFactoryClosure", evil_write),
        ("r2OverloadedCtorValue", evil_write),
        ("r2SpreadAfterUnknownSpread", evil_write),
        ("r2CallWithLeadingSpread", evil_write),
        ("r2TypedFieldInitializer", evil_write),
        ("r2TypedBoolDefaultKeepsElseBranch", evil_write),
    ];
    let mut failures = Vec::new();
    for (method, at) in shapes {
        let id = format!("DiReviewController.{method}");
        let process = ir["processes"]
            .as_array()
            .expect("processes")
            .iter()
            .find(|p| p["id"] == id.as_str())
            .unwrap_or_else(|| panic!("no process {id}"));
        let body = process["body"].as_array().cloned().unwrap_or_default();
        if !reaches(&body, &write(at)) {
            failures.push(format!(
                "{id}: {}",
                serde_json::to_string(&body).unwrap_or_default()
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));

    // Confirm single-token re-export actually resolved to `EvilWorker` (not
    // `NoopWorker` from GlobalFallbackModule or havoc).
    let reexport = ir["processes"]
        .as_array()
        .expect("processes")
        .iter()
        .find(|p| p["id"] == "DiReviewController.singleTokenReexport")
        .expect("singleTokenReexport")["body"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        reaches(&reexport, &|op| op["op"] == "write"
            && op["at"] == evil_write),
        "singleTokenReexport did not resolve EvilWorker: {reexport:?}"
    );

    // Module-load taint bypasses: destructured default in `new`, inherited
    // setter in `new`, and getter inside `@Module({...})`.
    let load_root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/callees-di-review-load");
    let load_ir = anabasis::extract(&load_root).unwrap_or_else(|e| panic!("{e:?}"));
    let lines: std::collections::BTreeSet<u32> = load_ir
        .uncovered
        .iter()
        .filter(|u| u.at.file == "src/load.module.ts")
        .map(|u| u.at.line)
        .collect();
    for want in [47u32, 48, 49, 57, 65, 80, 83] {
        assert!(
            lines.contains(&want),
            "missing module-load uncovered at line {want}; got {:?}",
            load_ir.uncovered
        );
    }

    // Round 2 generic-mode callback parameter shapes (`...hooks`, object
    // property callback, generic type parameter): every one must emit havoc.
    let gen_root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/callees-di-review-generic");
    let gen_ir = anabasis::extract(&gen_root).unwrap_or_else(|e| panic!("{e:?}"));
    let gen_json = serde_json::to_value(gen_ir).expect("the IR serializes");
    for name in ["withRestHooks", "withOptsHook", "withGenericHook"] {
        let proc = gen_json["processes"]
            .as_array()
            .expect("processes")
            .iter()
            .find(|p| p["id"] == name)
            .unwrap_or_else(|| panic!("no process {name}"));
        let body = proc["body"].as_array().cloned().unwrap_or_default();
        assert!(
            reaches(&body, &|op| op["op"] == "havoc"),
            "{name} did not emit havoc: {body:?}"
        );
    }
}
