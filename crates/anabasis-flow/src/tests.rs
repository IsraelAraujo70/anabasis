use super::*;

const HEAD: &str = "import { as, command, sql, trigger, combined, consumer, defer, finding, lastTry, limits, topic, answers, expect, fake, setup, clock, commit, crashes, maybe, oneOf, provider, quiet, running, someone, until, webhook, DELETE, type Each, flow, GET, readFrom, many, mutant, never, one, PATCH, POST, PUT, refused, regression, scenario, service, swap, table, together } from 'anabasis'
const w = one('W', { n: 0, on: false, s: ['A', 'B', 'C'] })
const rows = many('Row', 2, { k: 0, s: ['X', 'Y'] })
const more = (by: number) => w.n + by
const up = async () => { w.n += 1 }
function down() { w.n -= 1 }
never('below zero', () => w.n < 0)
";

fn read(text: &str) -> std::result::Result<Model, String> {
    let source = Text {
        label: "x.ts".into(),
        text: text.into(),
    };
    compile(&source, "X".into())
        .map(|(_, model, _)| model)
        .map_err(|r| source.say(&r))
}

fn top(body: &str) -> std::result::Result<Model, String> {
    read(&format!("{HEAD}{body}\n"))
}

/// The body of a flow that is about a row; its first line is line 10.
fn in_flow(body: &str) -> std::result::Result<Model, String> {
    top(&format!(
        "const run = flow('f', rows, {{ times: 1 }}, async (row) => {{\n  await POST('/a', {{ row }})\n  {body}\n}})"
    ))
}

/// Refused at this line, with a message that has this text.
fn refused(result: std::result::Result<Model, String>, line: usize, says: &str) {
    let error = match result {
        Ok(model) => panic!("accepted, wanted: {says}\n{}", model.tla),
        Err(e) => e,
    };
    assert!(
        error.starts_with(&format!("x.ts:{line}:")) && error.contains(says),
        "wanted line {line}: {says}\ngot: {error}"
    );
}

#[test]
fn what_a_flow_may_say_is_accepted() {
    for body in [
        "if (w.n === 0) { w.n = 1 } else if (w.on) w.n = 2\n  else { w.n -= 1 }",
        "let k = 1; k += w.n; w.n = k",
        "let word: 'A' | 'B' = 'A'; if (w.on) word = 'B'; w.s = word",
        "await up(); down(); w.n = more(2)",
        "w.on = rows.every((x) => x.k >= 0) || ['A', 'B'].includes(w.s)",
        "w.n = rows.filter((x) => x !== row && x.s === 'X').length + rows.length",
        "if ((w.s as string) === 'B') w.n++",
        "row.s = w.on ? 'X' : 'Y'",
        // tsc keeps `w.s` as 'A' after this `if` and refuses the next line, which is right.
        "if (w.s !== 'A') return\n  down()\n  if (w.s === 'B') w.n = 1",
        "if (row.k > 0) return refused()\n  row.k = 1",
    ] {
        if let Err(e) = in_flow(body) {
            panic!("{body}\n{e}");
        }
    }
}

#[test]
fn a_form_outside_the_subset_is_refused_with_its_line_and_what_to_write() {
    for (body, says) in [
        ("while (w.n < 2) w.n += 1", "a loop has no fixed end"),
        (
            "for (let i = 0; i < 2; i++) w.n += 1",
            "a loop has no fixed end",
        ),
        ("for (const r of w) r.k = 1", "has to be a `many`"),
        ("for (let r of rows) r.k = 1", "a loop goes over the rows"),
        ("for (const r of rows) { continue }", "goes over every row"),
        ("try { w.n = 1 } catch { w.n = 2 }", "there is no `try`"),
        ("switch (w.s) { case 'A': w.n = 1 }", "use `if`"),
        ("throw 'no'", "write `throw new Error("),
        ("const f = () => 1", "at the top of the file"),
        ("function f() {}", "at the top of the file"),
        ("var k = 1", "use `const` or `let`"),
        ("let k", "give it a value"),
        ("const { n } = w", "one name here, not a pattern"),
        ("w.n === 3", "a value that nobody uses"),
        ("more(1)", "a value that nobody uses"),
        ("'text'", "a value that nobody uses"),
        ("w.n *= 2", "use `=`, `+=` or `-=`"),
        ("w.n = 0.5", "only whole numbers"),
        ("w.n = 3000000000", "too big"),
        ("w.n = w.n / 2", "the operators are"),
        ("w.n = w.n % 2", "the operators are"),
        ("w.on = w.n == 1", "`===`"),
        ("w.n = w?.n", "not `?.`"),
        ("w.n = w.n ?? 1", "`??` has nothing to do"),
        ("w.n = null", "there is no `null`"),
        ("w['n'] = 1", "only a `let` or a field"),
        ("w.n = w['n']", "name the field"),
        ("w.n = (w.on = true) ? 1 : 2", "a line of its own"),
        ("w.n = [1, 2].length", "a list only goes in"),
        ("w.s = `a\nb`", "a text has no line breaks"),
    ] {
        refused(in_flow(body), 10, says);
    }
}

#[test]
fn names_fields_and_types_are_checked_without_a_typescript_compiler() {
    for (body, says) in [
        ("w.x = 1", "`w` has no field `x`. It has n, on, s"),
        ("w.n = w.total", "`w` has no field `total`"),
        ("row.n = 1", "`rows` has no field `n`"),
        ("w.n = Date.now()", "does not declare `Date`"),
        ("console.log(w.n)", "does not declare `console`"),
        ("w.n = other", "does not declare `other`"),
        ("await sleep(1)", "does not declare `sleep`"),
        ("defer('x')", "write `throw defer("),
        ("await lastTry()", "leave the `await` out"),
        ("if (w.n) w.n = 1", "a condition is true or false"),
        ("if (w.on && w.n) w.n = 1", "a condition is true or false"),
        ("w.on = !w.n", "a condition is true or false"),
        (
            "if (w.s === 'D') w.n = 1",
            "never equal: one side is 'A', 'B', 'C', the other is 'D'",
        ),
        ("if (['A', 'D'].includes(w.s)) w.n = 1", "never equal"),
        ("if (w.s === 1) w.n = 1", "never equal"),
        (
            "w.s = 'D'",
            "this is 'D', and the place takes 'A', 'B', 'C'",
        ),
        ("w.n = 'A'", "the place takes a number"),
        ("w.n = true", "the place takes a number"),
        ("w.n = w.s < 'B' ? 1 : 2", "has to be a number"),
        ("w.s += 'A'", "only a number goes up or down"),
        ("let word = 'A'; w.s = word", "this is any text"),
        ("const k = 1; k = 2", "declare it with `let`"),
        ("let k = 1; let k = 2", "already used"),
        ("w = 1", "`w` cannot change"),
        ("row = 1", "does not change"),
        ("w.n = rows.k", "`rows` is many rows"),
        ("rows.k = 1", "`rows` is many rows"),
        ("w.n = w", "name one of its fields"),
        ("w.n = more", "call it, `more()`"),
        ("w.n = more()", "`by` is missing"),
        ("w.n = more(1, 2)", "an argument too many"),
        ("w.n = more('A')", "the place takes a number"),
        ("w.n = down()", "this gives no value"),
        ("w.n = 1 + rows.map((x) => x.k)", "there is no `map`"),
        ("w.on = rows.some((x) => x.z)", "no field `z`"),
        (
            "w.on = rows.some((x) => { return true })",
            "write one expression",
        ),
        ("w.on = w.some((x) => true)", "has to be a `many`"),
        ("w.n = w.on ? 1 : 'A'", "the two sides give different types"),
    ] {
        refused(in_flow(body), 10, says);
    }
}

#[test]
fn an_await_that_is_missing_or_does_nothing_is_refused() {
    refused(
        in_flow("up()"),
        10,
        "`up` is `async`: call it with `await up(...)`",
    );
    refused(in_flow("await down()"), 10, "`down` does not wait");
    refused(
        in_flow("w.n = 1 + (await up())"),
        10,
        "does more than give a value",
    );
    refused(
        in_flow("await POST('/b')"),
        10,
        "a request only starts a flow",
    );
    refused(in_flow("POST('/b')"), 10, "a request only starts a flow");
    refused(
        in_flow("run('row1')"),
        10,
        "a flow does not start another flow",
    );
    refused(
        top("flow('f', async () => {\n  POST('/a')\n})"),
        9,
        "wait for it: `await POST(...)`",
    );
    refused(
        top("flow('f', async () => {\n  w.n = 1\n})"),
        9,
        "a flow begins with what starts it",
    );
}

#[test]
fn refused_says_the_truth_or_is_refused() {
    refused(
        in_flow("w.n = 1\n  return refused()"),
        11,
        "something already changed",
    );
    refused(
        in_flow("if (w.on) down()\n  if (w.n > 0) return refused()"),
        11,
        "something already changed",
    );
    refused(in_flow("if (w.n > 0) refused()"), 10, "`return refused()`");
    refused(
        top("function no() {\n  return refused()\n}\nflow('f', async () => { await POST('/a') })"),
        9,
        "it goes in a flow that one starts",
    );
    refused(in_flow("return\n  w.n = 1"), 11, "this never happens");
    refused(in_flow("return 1"), 10, "nobody gets what a flow returns");
}

#[test]
fn code_that_no_flow_reaches_is_checked_too() {
    let flow = "\nflow('f', async () => { await POST('/a') })";
    for (function, says) in [
        ("const unused = () => w.x > 1", "no field `x`"),
        ("function unused() { w.s = 'D' }", "the place takes"),
        ("function unused(a) { w.n = a }", "say the type of `a`"),
        ("function unused(a: Date) { w.n = 1 }", "the type `Date`"),
        (
            "function unused() { if (w.on) return 1 }",
            "nothing in another",
        ),
        (
            "function unused() { if (w.on) return 1; return 'A' }",
            "another `return` gives",
        ),
        (
            "function unused(): number { return 'A' }",
            "the function gives 'A'",
        ),
        ("function unused() { unused() }", "calls itself"),
        ("const a = () => b()\nconst b = () => a()", "calls itself"),
        ("const w2 = w.n", "read once, before anything happens"),
        ("const w2 = more(1)", "read once, before anything happens"),
        ("const w = 1", "already used in this file"),
        ("let k = 1", "use `const`"),
        ("w.n = 1", "at the top of a flow file"),
        ("more(1)", "nothing runs here"),
        ("class A {}", "at the top of a flow file"),
        ("interface A {}", "no interfaces"),
        ("one('X', { n: 0 })", "does not belong at the top"),
    ] {
        refused(top(&format!("{function}{flow}")), 8, says);
    }
}

#[test]
fn the_top_of_the_file_is_checked() {
    let flow = "\nflow('f', async () => { await POST('/a') })";
    for (line, says) in [
        ("const a = one('A', {})", "no fields"),
        ("const a = one('A', { s: [] })", "needs its words"),
        ("const a = one('A', { s: ['X', 'X'] })", "twice"),
        ("const a = one('A', { n: 0, n: 1 })", "twice"),
        ("const a = one('A', { n: w.n })", "read once"),
        ("const a = one('A')", "write its fields"),
        ("const a = many('A', 0, { n: 0 })", "from 1 up"),
        ("const a = many('A', 1000, { n: 0 })", "at most 100"),
        ("const a = many('A', ['x', 'x'], { n: 0 })", "twice"),
        ("const a = POST('/a')", "gives no value to keep"),
        (
            "never('below zero', () => w.on)",
            "already a `never('below zero')`",
        ),
        ("never('x', () => w.n)", "a condition is true or false"),
        ("never('x', () => { return w.on })", "one expression"),
        ("never('x', async () => w.on)", "one expression"),
        ("never('x')", "write `never("),
        (
            "never('x', () => rows.length > 1)",
            "reads nothing that changes",
        ),
        ("const m = mutant('m')", "say which `never` it breaks"),
        (
            "const m = mutant('m', 'nope')",
            "there is no `never('nope', ...)`",
        ),
        ("mutant('m', 'below zero')", "this mutant changes nothing"),
        (
            "mutant('m', 'below zero', swap(w, 1))",
            "a function or of a constant",
        ),
        (
            "mutant('m', 'below zero', swap(more, 1))",
            "the function that takes its place",
        ),
        (
            "mutant('m', 'below zero', swap(more, () => true))",
            "the real one gives a number",
        ),
        (
            "mutant('m', 'below zero', swap(more, (a, b) => 1))",
            "more parameters",
        ),
        (
            "mutant('m', 'below zero', swap(more, () => { return 1 }))",
            "has to be too",
        ),
        (
            "mutant('m', 'below zero', swap(up, () => {}))",
            "both are `async`",
        ),
        (
            "mutant('m', 'below zero', swap(nope, () => 1))",
            "does not declare `nope`",
        ),
        (
            "const m = mutant('m', 'below zero', swap(more, () => 1))",
            "without `const`",
        ),
        ("readFrom(w, GET('/s'), { x: 'y' })", "no field `x`"),
        ("readFrom(w, POST('/s'))", "write `GET('/path')`"),
        ("readFrom(more, GET('/s'))", "is read somewhere"),
        ("readFrom(rows, GET('/s'))", "say where each row is"),
        ("readFrom(rows, table('r', 'true'))", "say which row it is"),
        (
            "trigger(up, sql('SELECT 1'))",
            "not a flow kept in a `const`",
        ),
        (
            "readFrom(rows, table('r', \"id = '{id}'\"))",
            "take `{id}` out of the quotes",
        ),
        (
            "readFrom(rows, table('r', \"a = 'it''s' AND id = 'r-{id}'\"))",
            "take `{id}` out of the quotes",
        ),
        ("readFrom(w, GET('/s'), 'data')", "say where the field goes"),
        (
            "readFrom(w, GET('/s')); readFrom(w, GET('/t'))",
            "already read from another place",
        ),
        ("readFrom(w, GET('/s', { who: 'a' }))", "no option `who`"),
        ("service()", "name the service"),
        (
            "scenario('s', async () => { await more(1) })",
            "with a flow of this file",
        ),
        (
            "scenario('s', async () => { w.n = 1 })",
            "a step is `await pay('t1')`",
        ),
        (
            "const g = flow('g', { atOnce: 0 }, async () => { await POST('/a') })",
            "`atOnce` is a number",
        ),
        (
            "const g = flow('g', { retries: 2 }, async () => { await POST('/a') })",
            "no option `retries`",
        ),
        (
            "const g = flow('g', w, async () => { await POST('/a') })",
            "has to be a `many`",
        ),
        ("const g = flow('g', () => { })", "an `async` function"),
        (
            "const g = flow('g', async (row) => { await POST('/a') })",
            "not about a row",
        ),
        (
            "const g = flow('g', async () => { await POST('/a', { n: w.n }) })",
            "fixed values",
        ),
        (
            "const g = flow('g', async () => { await POST('/a', {}, { by: 'me' }) })",
            "no option `by`",
        ),
    ] {
        refused(top(&format!("{line}{flow}")), 8, says);
    }
    let run = "const run = flow('f', rows, async (row) => { await POST('/a', { row }) })\n";
    for (line, says) in [
        (
            "scenario('s', async () => { await run('t9') })",
            "The ids are 'row1', 'row2'",
        ),
        (
            "scenario('s', async () => { await run() })",
            "say which row",
        ),
        ("regression('s', async () => { run('row1') })", "a step is"),
        (
            "scenario('s', async () => { await together(run('row1')) })",
            "two calls or more",
        ),
    ] {
        refused(top(&format!("{run}{line}")), 9, says);
    }
}

#[test]
fn imports_are_checked() {
    for (line, says) in [
        (
            "import { queue } from 'anabasis'",
            "anabasis has no word `queue`",
        ),
        (
            "import { flows } from 'anabasis'",
            "anabasis has no word `flows`",
        ),
        ("import { flow as f } from 'anabasis'", "keep their names"),
        ("import * as a from 'anabasis'", "by name"),
        (
            "import { readFile } from 'node:fs'",
            "only imports from 'anabasis'",
        ),
        (
            "import { flow } from 'anabasis' with { a: 'b' }",
            "nothing after its file",
        ),
        ("declare const w: number", "nothing is declared elsewhere"),
        ("const w = one('W', { n: 0 })", "import `one`"),
        ("const w = ", "not valid TypeScript"),
    ] {
        refused(read(line), 1, says);
    }
    let nothing = read("import { one } from 'anabasis'\n").unwrap_err();
    assert!(nothing.contains("there is no `never`"), "{nothing}");
    let nothing = read(HEAD).unwrap_err();
    assert!(nothing.contains("there is no `flow`"), "{nothing}");
}

#[test]
fn names_that_would_meet_in_the_model_stay_apart() {
    let model = read(
        "import { flow, never, one, POST } from 'anabasis'
const a = one('A', { b_c: 0, 'é': 0 })
const a_b = one('A_B', { c: 0, E: 0, 'is': 0 })
flow('next', async () => { await POST('/a'); a.b_c = 1 })
flow('Next!', async () => { await POST('/a'); a_b.c = 1 })
never('ação', () => a.b_c > 5)
never('acao', () => a_b.c > 5)
",
    )
    .unwrap();
    let actions: Vec<_> = model.actions.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(actions, ["Next_2", "Next_3"]);
    assert_eq!(model.rules, ["Never_acao", "Never_acao_2"]);
    let names: Vec<_> = model.variables.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(names, ["a_b_c", "a_e", "a_b_c_2", "a_b_E", "a_b_is"]);
}

/// Each line uses the last value three times: as text it would triple 60 times.
#[test]
fn a_value_changed_many_times_does_not_make_the_model_explode() {
    let lines = "if (w.n < 3) w.n += 1\n  if (w.n > 5) w.n -= 1\n  ".repeat(30);
    let model = in_flow(&lines).unwrap();
    assert!(model.tla.len() < 20_000, "{} bytes", model.tla.len());
    // And under a `some`, where a name has to stay inside.
    let deep = (0..8).fold("const f0 = (n: number) => n\n".to_string(), |all, i| {
        all + &format!("const f{} = (n: number) => f{i}(n) + f{i}(n)\n", i + 1)
    });
    let model = top(&format!(
        "{deep}flow('f', async () => {{ await POST('/a') }})\nnever('x', () => rows.some((r) => f8(r.k) > 1))"
    ));
    let size = model.unwrap().tla.len();
    assert!(size < 20_000, "{size} bytes");
}

/// Found by comparing random files with the prototype, which has this defect.
#[test]
fn a_some_over_a_value_that_has_a_some_of_its_own() {
    let model = in_flow(
        "w.on = rows.some((x) => x.k > 0)\n  w.n = rows.filter((x) => w.on && x.k > w.n).length",
    );
    let tla = model.unwrap().tla;
    let step = tla.split("w_n' = ").nth(1).unwrap().lines().next().unwrap();
    let row = regex::Regex::new(r"x\d+ \\in").unwrap();
    let rows: Vec<_> = row.find_iter(step).map(|m| m.as_str()).collect();
    assert_eq!(rows.len(), 2, "{step}");
    assert_ne!(rows[0], rows[1], "{step}");
}

#[test]
fn functions_that_double_each_other_are_refused_and_not_tried() {
    let deep = (0..40).fold("const f0 = (n: number) => n\n".to_string(), |all, i| {
        all + &format!("const f{} = (n: number) => f{i}(n) + f{i}(n)\n", i + 1)
    });
    let result = top(&format!(
        "{deep}flow('f', async () => {{ await POST('/a') }})"
    ));
    refused(result, 18, "too large with everything that it calls");
    let deep = (0..40).fold("function g0() { w.n = 1 }\n".to_string(), |all, i| {
        all + &format!("function g{}() {{ g{i}(); g{i}() }}\n", i + 1)
    });
    let result = top(&format!(
        "{deep}flow('f', async () => {{ await POST('/a') }})"
    ));
    refused(result, 18, "too large with everything that it calls");
}

#[test]
fn a_flow_with_too_many_paths_is_refused_and_not_tried() {
    let lines =
        "if (w.on) down()\n  if (w.n > 1) down()\n  if (w.n > 2) down()\n  w.on = !w.on\n  "
            .repeat(12);
    refused(in_flow(&lines), 9, "more than 20000 paths");
}

#[test]
fn the_values_that_the_checker_prints() {
    let of = |text| -> Vec<(String, String)> {
        let cells = story::cells(text).into_iter();
        cells.map(|(path, v)| (path.join("/"), v)).collect()
    };
    let at = |path: &str, v: &str| (path.to_string(), v.to_string());
    assert_eq!(of("-3"), [at("", "-3")]);
    assert_eq!(of("\"a, b\""), [at("", "a, b")]);
    assert_eq!(
        of("[t1 |-> \"A\", t2 |-> \"B\"]"),
        [at("t1", "A"), at("t2", "B")]
    );
    assert_eq!(
        of("(\"a b\" :> \"x @@ y\" @@ \"c-d\" :> 1)"),
        [at("a b", "x @@ y"), at("c-d", "1")]
    );
    assert_eq!(
        of("[t1 |-> <<\"idle\", \"a>>, [b\">>, t2 |-> <<\"-\", 2>>]"),
        [
            at("t1/1", "idle"),
            at("t1/2", "a>>, [b"),
            at("t2/1", "-"),
            at("t2/2", "2")
        ]
    );
}

/// The editor reads `npm/anabasis.d.ts`: a word there that the reader does not
/// know would look right until `check`.
#[test]
fn the_types_for_the_editor_have_the_same_words() {
    let types = include_str!("../../../npm/anabasis.d.ts");
    let exported = regex::Regex::new(r"(?m)^export (?:function|type|const) (\w+)").unwrap();
    let mut words: Vec<_> = exported
        .captures_iter(types)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    words.sort_unstable();
    words.dedup();
    let mut ours = [
        resolve::WORDS,
        resolve::OF_PROVIDERS,
        api_test::WORDS,
        api_test::TYPES,
    ]
    .concat();
    ours.sort_unstable();
    assert_eq!(words, ours);
}

/// The step of the flow `f`, as the model has it.
fn step_of(model: &Model) -> &str {
    model
        .tla
        .split("F(key) ==")
        .nth(1)
        .unwrap()
        .split("\n\n")
        .next()
        .unwrap()
}

/// As JavaScript does: the value before the call, and then what the call gives.
#[test]
fn a_value_that_goes_up_is_read_before_what_it_goes_up_by() {
    let body = "w.n += bump()\n  let k = 1\n  k += bump()\n  row.k = k";
    let model = top(&format!(
        "function bump() {{ w.n = 100; return 5 }}\nflow('f', rows, async (row) => {{\n  await POST('/a')\n  {body}\n}})"
    ))
    .unwrap();
    let step = step_of(&model);
    assert!(step.contains("w_n' = 100"), "{step}");
    assert!(step.contains("![key] = (1 + 5)]"), "{step}");
    let model = top(
        "function bump() { w.n = 100; return 5 }\nflow('f', rows, async (row) => {\n  await POST('/a')\n  w.n += bump()\n})",
    )
    .unwrap();
    let step = step_of(&model);
    assert!(step.contains("w_n' = (w_n + 5)"), "{step}");
}

#[test]
fn refused_after_an_if_that_did_not_happen_is_accepted() {
    in_flow("if (w.on) { w.n = 1 }\n  if (!w.on) return refused()").unwrap();
    in_flow("if (w.on === true) w.n = 1\n  if (w.on !== true) return refused()").unwrap();
    in_flow("if (w.s !== 'A') w.n = 1\n  if (w.s === 'A') return refused()").unwrap();
    refused(
        in_flow("if (w.on) { w.n = 1 }\n  if (w.on) return refused()"),
        11,
        "something already changed",
    );
}

/// A mutant may not be ignored in part, nor take the process down.
#[test]
fn a_swap_that_cannot_be_followed_is_refused() {
    let flow =
        "\nflow('f', { times: LIMIT }, async () => { await POST('/a'); w.n = f(); w.s = WORD })
const LIMIT = 1";
    // `LIMIT` is read where the flow is, so it goes first.
    let file = |swap: &str| {
        top(&format!(
            "const LIMIT = 2\nconst f = () => g()\nconst g = () => STEP\nconst STEP = 1\nconst FIRST = 'A'\nconst WORD = FIRST\nmutant('m', 'below zero', {swap}){}",
            flow.split("\nconst LIMIT").next().unwrap()
        ))
    };
    for (swap, says) in [
        ("swap(f, () => f() + 1)", "it would never end"),
        ("swap(g, () => f())", "it would never end"),
        ("swap(STEP, STEP + 1)", "it would never end"),
        ("swap(LIMIT, 3)", "the same with any mutant"),
        ("swap(FIRST, 'B')", "was read with the words it has"),
    ] {
        refused(file(swap), 14, says);
    }
    file("swap(g, () => STEP + 1), swap(WORD, 'B')").unwrap();
    let whole = "const pay = flow('f', async () => { await POST('/a'); await up() })
mutant('m', 'below zero', swap(pay, async () => { w.n -= 9 }))";
    refused(
        top(whole),
        9,
        "swaps a piece of a flow, and never the whole",
    );
    top(&whole.replace("swap(pay,", "swap(up,")).unwrap();
    // The place that it goes to still takes only its words.
    refused(file("swap(WORD, 'D')"), 15, "the place takes 'A', 'B', 'C'");
    let declared = "function next(): 'A' | 'B' { return 'A' }
mutant('m', 'below zero', swap(next, () => 'B'))
flow('f', async () => { await POST('/a'); w.s = next() })";
    top(declared).unwrap();
}

#[test]
fn constants_and_swaps_count_for_the_size_too() {
    let flow = "flow('f', async () => { await POST('/a'); w.n = a40 })";
    let chain = (0..40).fold("const a0 = 1\n".to_string(), |all, i| {
        all + &format!("const a{} = a{i} + a{i}\n", i + 1)
    });
    refused(top(&format!("{chain}{flow}")), 19, "too large");
    let calls = |f: &str, n| {
        (0..n)
            .map(|_| format!("{f}()"))
            .collect::<Vec<_>>()
            .join(" + ")
    };
    let file = format!(
        "const f = () => 1\nconst g = () => {}\nconst h = () => {}\nconst i = () => {}\nmutant('m', 'below zero', swap(f, () => {}))\nflow('f', async () => {{ await POST('/a'); w.n = i() }})",
        calls("f", 40),
        calls("g", 40),
        calls("h", 40),
        ["w.n"; 40].join(" + "),
    );
    refused(top(&file), 10, "too large");
}

#[test]
fn types_made_of_types_are_read_once() {
    let types = (0..60).fold("type T0 = 'A'\n".to_string(), |all, i| {
        all + &format!("type T{} = T{i} | T{i}\n", i + 1)
    });
    top(&format!(
        "{types}flow('f', async () => {{ await POST('/a') }})"
    ))
    .unwrap();
}

#[test]
fn a_swap_does_not_get_a_word_past_the_type_of_a_start() {
    let file =
        "const a = 'A'\nconst only = (s: 'A') => s === 'A'\nconst v = one('V', { ok: only(a) })
mutant('m', 'below zero', swap(a, 'B'))\nflow('f', async () => { await POST('/a') })";
    refused(top(file), 11, "was read with the words it has");
}

#[test]
fn what_would_be_ignored_is_refused() {
    let flow = "\nflow('f', async () => { await POST('/a') })";
    for (line, says) in [
        ("import 'anabasis'", "import the words"),
        (
            "import type { Each, flow } from 'anabasis'",
            "import it without `type`",
        ),
        ("type A = Nope", "the type `Nope`"),
        ("type A = A", "the type `A`"),
        ("function a(this: number) { w.n = 1 }", "no `this`"),
        ("never('x', (): boolean => w.on)", "leave the type out"),
        (
            "never('x', () => rows.some((r): boolean => r.k > 0))",
            "leave the type out",
        ),
        ("scenario('s', async (a: number) => { })", "write the steps"),
        (
            "const g = flow('g', async (): Promise<void> => { await POST('/a') })",
            "leave the type out",
        ),
        (
            "const g = flow('g', async () => { await POST(12) })",
            "the path is a text",
        ),
    ] {
        refused(top(&format!("{line}{flow}")), 8, says);
    }
    // In JavaScript both lines fail: the inner name hides the outer one from the start.
    refused(in_flow("const more = 1"), 10, "pick another");
    refused(in_flow("const w = w.n + 1"), 10, "pick another");
}

#[test]
fn a_let_inside_another_has_its_own_name() {
    let model = top(
        "const big = (r: Each<typeof rows>) => r.k + r.k + r.k + r.k + r.k + r.k
flow('f', rows, async (row) => {
  await POST('/a')
  const has = rows.some((a) => big(a) > 0 && big(a) < 100)
  w.n = rows.filter((c) => has && big(c) === 0 && big(c) < 100).length
})",
    )
    .unwrap();
    let lets = regex::Regex::new(r"(v\d+) ==").unwrap();
    let mut names: Vec<_> = lets
        .captures_iter(&model.tla)
        .map(|c| c[1].to_string())
        .collect();
    let all = names.len();
    names.sort();
    names.dedup();
    assert!(all >= 2 && names.len() == all, "{}", model.tla);
}

#[test]
fn a_mutant_may_have_the_name_of_a_word_of_the_configuration() {
    let model = top("const a = mutant('INVARIANTS', 'below zero')\nconst b = mutant('design', 'below zero')\nflow('f', async () => { await POST('/a'); w.on = a || b })").unwrap();
    assert!(
        model.checks[1].cfg.contains("INVARIANTS_2 = TRUE"),
        "{}",
        model.checks[1].cfg
    );
    assert_ne!(model.checks[2].name, "design");
    let model =
        top("const a = mutant('TYPE', 'below zero')\nflow('f', async () => { await POST('/a'); w.on = a })")
            .unwrap();
    assert!(
        model.checks[1].cfg.contains("TYPE_2 = TRUE"),
        "{}",
        model.checks[1].cfg
    );
}

#[test]
fn what_nothing_uses_is_a_warning_and_a_mutant_of_it_is_refused() {
    let flow = "\nflow('f', async () => { await POST('/a'); w.n = more(1); down(); await up() })";
    let source = Text {
        label: "x.ts".into(),
        text: format!("{HEAD}const idle = () => w.n\nconst LIMIT = 1{flow}\n"),
    };
    let (program, ..) = compile(&source, "X".into()).unwrap();
    let lines: Vec<_> = (program.warnings.iter())
        .map(|(at, _)| source.place(*at).line)
        .collect();
    assert_eq!(lines, [8, 9]);
    refused(
        top(&format!(
            "const idle = () => 1\nmutant('m', 'below zero', swap(idle, () => 2)){flow}"
        )),
        9,
        "nothing uses `idle`",
    );
    // The mutant is only where no path leads.
    refused(
        top("const bug = mutant('m', 'below zero')\nflow('f', async () => { await POST('/a'); if (w.on) { w.n = 1 }
  if (!w.on) {
    if (w.on) { if (bug) w.n = 2 }
    return refused()
  } })"),
        8,
        "changes nothing that a flow does",
    );
    for mutant in [
        "const start = 1\nconst v = one('V', { n: start })\nmutant('m', 'below zero', swap(start, 2))",
        "\nconst bug = mutant('m', 'below zero')\nconst v = one('V', { n: bug ? 1 : 2 })",
    ] {
        let line = 8 + mutant.lines().position(|l| l.contains("mutant(")).unwrap();
        refused(
            top(&format!("{mutant}{flow}")),
            line,
            "changes nothing that a flow does",
        );
    }
}

#[test]
fn what_a_flow_may_wait_for_is_accepted() {
    for body in [
        "await commit()\n  w.n = 1",
        "await until(() => w.on)\n  await clock('1 day'); await webhook('paid'); await someone('an operator')",
        "const answer = await provider('paid', 'refused')\n  if (answer === 'paid') w.n = 1",
        "w.s = await provider('A', 'B')",
        "const word = oneOf('A', 'B')\n  w.s = word",
        "if (maybe('it fails')) w.n = 1",
        "if (w.on && !maybe('it fails') || maybe('both')) return\n  w.n = 1",
        "const fails = maybe('it fails') && w.on\n  w.on = fails",
        "if (w.n > 0) { await commit(); w.n = 1 }\n  down()",
    ] {
        if let Err(e) = in_flow(body) {
            panic!("{body}\n{e}");
        }
    }
}

#[test]
fn waiting_in_the_wrong_way_is_refused() {
    for (body, says) in [
        ("commit()", "wait for it: `await commit(...)`"),
        ("clock('1 day')", "wait for it: `await clock(...)`"),
        ("await commit(1)", "takes nothing"),
        ("await clock()", "what happens is missing"),
        ("await until(w.on)", "write `await until(() => ...)`"),
        (
            "await until(() => w.on, { within: '9s' })",
            "only for an `until` of a `scenario`",
        ),
        ("await until(() => w.n)", "a condition is true or false"),
        ("await until(() => maybe('x'))", "`maybe` goes alone"),
        ("await provider()", "say what it may be"),
        ("await provider('a', 'a')", "'a' is here twice"),
        (
            "await provider('bank', () => 'a')",
            "at the top of the file",
        ),
        ("await oneOf('a', 'b')", "leave the `await` out"),
        ("await refused()", "leave the `await` out"),
        (
            "if ((await provider('a', 'b')) === 'a') w.n = 1",
            "a line of its own",
        ),
        (
            "if (await provider('a', 'b') === 'z') w.n = 1",
            "a line of its own",
        ),
        ("w.n = 1 + (maybe('x') ? 1 : 2)", "`maybe` goes alone"),
        ("w.on = w.on === maybe('x')", "`maybe` goes alone"),
        ("maybe('x')", "`maybe` goes alone"),
        ("if (maybe()) w.n = 1", "what may happen is missing"),
        ("if (oneOf('A', 'B') === 'A') w.n = 1", "a line of its own"),
        ("w.s = oneOf('A', 'Z')", "the place takes 'A', 'B', 'C'"),
        ("w.on = running(more)", "nobody ever sees it running"),
        ("w.on = running('up')", "with a function"),
        ("crashes(1)", "`crashes` does not belong here"),
        ("const n = await commit()", "this gives no value"),
        ("oneOf('a', 'b')", "nobody uses the answer"),
        ("await provider('a', 'b')", "nobody uses the answer"),
    ] {
        refused(in_flow(body), 10, says);
    }
    // Something may change `w.n` while it waits, and this would write over it.
    let add = "const five = provider('five', () => 5)\nflow('f', async () => {\n  await POST('/a')\n  w.n += await five()\n})";
    refused(top(add), 11, "a change made meanwhile would be lost");
    refused(
        in_flow("await commit()\n  return refused()"),
        11,
        "after a wait nobody knows",
    );
    refused(
        top("flow('f', async () => {\n  await clock('1 day')\n  return refused()\n})"),
        10,
        "answers a request",
    );
}

#[test]
fn providers_and_crashes_are_checked() {
    let flow = "\nflow('f', async () => { await POST('/a'); await commit(); w.n = 1 })";
    for (line, says) in [
        (
            "const p = provider('p')",
            "write `provider('bank', () => { ... })` here",
        ),
        (
            "const p = provider('p', async () => 'a')",
            "takes and waits for nothing",
        ),
        (
            "const p = provider('p', (a: number) => 'a')",
            "takes and waits for nothing",
        ),
        (
            "const p = provider('p', () => { w.n = 1 })",
            "a provider answers something",
        ),
        ("crashes()", "say how many times"),
        ("limits()", "write `limits({ states:"),
        ("limits({})", "write `limits({ states:"),
        ("limits({ states: 0 })", "1 or more"),
        ("limits({ seconds: 9 })", "no option `seconds`"),
        ("limits({ states: 9 }); limits({ states: 9 })", "here twice"),
        ("crashes(0)", "from 1 up"),
        ("crashes(1, { always: true })", "no option `always`"),
        ("crashes(1, { duringProvider: 1 })", "`true` or `false`"),
        ("crashes(1, { duringProvider: w.on })", "read once"),
        (
            "const g = flow('g', { atOnce: 2 }, async () => { await POST('/g') })",
            "this flow never waits",
        ),
    ] {
        refused(top(&format!("{line}{flow}")), 8, says);
    }
    refused(
        top(&format!("crashes(1)\ncrashes(1){flow}")),
        9,
        "here twice",
    );
    let still = "\nflow('f', async () => { await POST('/a'); w.n = 1 })";
    refused(top(&format!("crashes(1){still}")), 8, "no flow waits");
    let asks = "\nflow('f', async () => { await POST('/a'); w.s = await provider('A', 'B') })";
    refused(
        top(&format!("crashes(1){asks}")),
        8,
        "`crashes(1, { duringProvider: true })`",
    );
    top(&format!("crashes(1, {{ duringProvider: true }}){asks}")).unwrap();
    let swapped =
        "const p = provider('p', () => 'a')\nmutant('m', 'below zero', swap(p, () => 'a'))";
    refused(top(&format!("{swapped}{flow}")), 9, "nothing uses `p`");
    let call = "const p = provider('p', () => oneOf('a', 'b'))\nflow('f', async () => {\n  await POST('/a')\n  ";
    refused(top(&format!("{call}const a = p() }})")), 11, "`await p()`");
    refused(
        top(&format!("{call}const a = await p(1) }})")),
        11,
        "takes nothing",
    );
}

/// The steps and variables of the flow `f` that waits.
fn names_of(model: &Model) -> (Vec<&str>, Vec<&str>) {
    (
        model.actions.iter().map(|a| a.name.as_str()).collect(),
        model.variables.iter().map(|v| v.name.as_str()).collect(),
    )
}

/// What a flow does not read again after a wait would only make more states.
#[test]
fn only_what_is_read_after_a_wait_is_kept() {
    let model = in_flow(
        "const used = w.n\n  const lost = row.k\n  if (lost > 9) return\n  await commit()\n  w.n = used",
    )
    .unwrap();
    let (actions, variables) = names_of(&model);
    assert_eq!(actions, ["F", "F_commit_1"]);
    assert_eq!(
        variables,
        [
            "w_n", "w_on", "w_s", "rows_k", "rows_s", "F_left", "F_at", "F_used"
        ]
    );
}

/// The same function waits in one place for each call, and a parameter that is
/// not always the same is remembered.
#[test]
fn a_function_called_twice_waits_in_two_places() {
    let file = |second: &str| {
        top(&format!(
            "async function add(k: number) {{\n  await commit()\n  w.n += k\n}}\nflow('f', async () => {{\n  await POST('/a')\n  await add(1)\n  {second}\n}})"
        ))
        .unwrap()
    };
    let model = file("await add(2)");
    let (actions, variables) = names_of(&model);
    assert_eq!(actions, ["F", "F_commit_1", "F_commit_2"]);
    assert!(!variables.contains(&"F_k"), "{variables:?}");
    assert!(model.tla.contains("w_n' = (w_n + 1)") && model.tla.contains("w_n' = (w_n + 2)"));
    // One call with a value that depends on the path.
    let model = file("let k = 1\n  if (w.on) k = 2\n  if (w.n > 5) k = 3\n  await add(k)");
    assert!(names_of(&model).1.contains(&"F_k"), "{}", model.tla);
    let two_paths = "let k = 1\n  if (w.on) { down(); k = 2 }\n  await add(k)";
    let model = file(two_paths);
    assert!(names_of(&model).1.contains(&"F_k"), "{}", model.tla);
}

/// A choice that is not the answer is not told as one.
#[test]
fn the_answer_of_a_provider_is_what_it_returns() {
    let answers = |provider: &str, after: &str| {
        let model = top(&format!(
            "const bank = provider('bank', () => {{ {provider} }})\nflow('f', async () => {{\n  await POST('/a')\n  const answer = await bank()\n  {after}\n}})"
        ))
        .unwrap();
        let all: Vec<_> = model.actions[1..]
            .iter()
            .map(|a| a.answer.clone())
            .collect();
        all
    };
    let some = |w: &str| Some(w.to_string());
    let same = "const how = oneOf('fast', 'slow'); if (how === 'fast') w.n = 1; return 'paid'";
    assert_eq!(answers(same, "w.n = 1"), [some("paid"), some("paid")]);
    let caller = "const s = oneOf('A', 'B'); w.s = s";
    assert_eq!(
        answers("return 'paid'", caller),
        [some("paid"), some("paid")]
    );
    let two = "const a = oneOf('paid', 'lost'); return a";
    assert_eq!(
        answers(two, "if (answer === 'paid') w.n = 1"),
        [some("paid"), some("lost")]
    );
    let either = "if (w.on) return 'paid'; return 'lost'";
    assert_eq!(answers(either, "if (answer === 'paid') w.n = 1"), [None]);
}

#[test]
fn the_steps_of_a_scenario_are_checked() {
    let head = "const bank = provider('bank', () => oneOf('paid', 'lost'))\nconst count = provider('count', () => 1)
const run = flow('f', rows, async (row) => {\n  await POST('/a')\n  w.s = 'B'\n  await commit()\n  const a = await bank()\n  if (a === 'paid') row.k = 1\n  const n = await count()\n  w.n = n\n})\n";
    let file = |line: &str| top(&format!("{head}{line}"));
    let scene = |body: &str| {
        file(&format!(
            "scenario('s', async () => {{ await run('row1'); {body} }})"
        ))
    };
    for body in [
        "await bank.answers('paid')",
        "await bank.called()",
        "expect(w.n).toBe(1)",
        "expect(rows.some((r) => r.k > 0)).toBe(true)",
        "expect(w.s).toBeOneOf(['A', 'B'])",
        "await until(() => w.s === 'B')",
        "await until(() => w.s === 'B', { within: '90s' })",
    ] {
        scene(body).unwrap_or_else(|e| panic!("{body}\n{e}"));
    }
    for (body, says) in [
        (
            "await bank.answers('refused')",
            "`bank` answers 'paid', 'lost', never 'refused'",
        ),
        ("await count.answers('1')", "it has to answer words"),
        ("await bank.answers()", "write `await bank.answers('...')`"),
        ("await bank.waits()", "write `await bank.answers('...')`"),
        ("bank.called()", "a step is"),
        ("await bank()", "a step is"),
        ("await expect(w.n).toBe(1)", "without `await`"),
        ("expect(w.n)", "write `expect("),
        ("expect(w.n).toEqual(1)", "write `expect("),
        ("expect(w.n).toBe('1')", "never equal"),
        ("expect(w.s).toBe('Z')", "never equal"),
        ("expect(w.s).toBeOneOf(['A', 'Z'])", "never equal"),
        ("expect(w.s).toBeOneOf([])", "write `expect("),
        ("expect(w.s).toBeOneOf('A')", "write `expect("),
        ("expect(1).toBe(1)", "reads nothing that changes"),
        ("await until(() => true)", "reads nothing that changes"),
        ("await until(() => w.on, '90s')", "write how long to wait"),
        (
            "await until(() => w.on, { within: 90 })",
            "how long to wait",
        ),
        (
            "await until(() => w.on, { within: '0s' })",
            "write how long to wait",
        ),
        (
            "await until(() => w.on, { within: '2 days' })",
            "write how long to wait",
        ),
        (
            "await until(() => w.on, { every: '1s' })",
            "`until` has no option `every`",
        ),
        ("until(() => w.on)", "a step is"),
        ("w.n = 1", "a step is"),
        ("await commit()", "a step is"),
    ] {
        refused(scene(body), 19, says);
    }
    for (line, says) in [
        (
            "scenario('s', async () => { await bank.called() })",
            "no flow begins here",
        ),
        ("answers(bank)", "is missing"),
        ("answers(run, 'bank')", "not a provider of this file"),
        ("answers(count, 'count')", "it has to answer words"),
        ("answers(bank, '../bank')", "write only the name"),
        (
            "readFrom(w, fake('bank'))",
            "say which provider it stands for",
        ),
        ("setup()", "the file is missing"),
    ] {
        refused(file(line), 19, says);
    }
    refused(
        in_flow("expect(w.n).toBe(1)"),
        10,
        "`expect` goes in a `scenario`",
    );
    refused(
        read("import { standsFor } from 'anabasis'"),
        1,
        "goes in `providers/<name>.ts`",
    );
}

/// A scenario reads the design as it is, so it gives no data to a mutant.
#[test]
fn a_scenario_does_not_look_at_the_mutants() {
    let model = top("mutant('m', 'below zero', swap(more, () => -1))
const run = flow('f', async () => { await POST('/a'); w.n = more(1) })
scenario('s', async () => { await run(); expect(more(1)).toBe(2) })")
    .unwrap();
    assert!(model.checks[1].control.is_none());
    assert!(!model.tla.contains("_data"), "{}", model.tla);
    assert!(!model.scenarios.unwrap().tla.contains("IF M "));
}

/// A consumer of `asked`, about nothing, with this body from line 12.
fn in_consumer(body: &str) -> std::result::Result<Model, String> {
    top(&format!(
        "const asked = topic('asked')
const about = topic('about', rows)
flow('f', async () => {{ await POST('/a'); asked.send(); for (const r of rows) about.send(r) }})
consumer(asked, {{ retries: 1 }}, async () => {{
  {body}
}})
consumer(about, {{ retries: 0 }}, async (row) => {{ row.k = 1 }})"
    ))
}

#[test]
fn what_a_consumer_may_say_is_accepted() {
    for body in [
        "throw new Error('no')",
        "w.n = 1\n  throw new Error(`no`)",
        "if (lastTry()) w.n = 1\n  else throw defer('later')",
        "await until(() => w.on)\n  w.n = 1",
        "await commit()\n  asked.send()",
        "for (const row of rows) { row.k = 1; about.send(row); await commit() }",
        "for (const row of rows) if (row.k > 0) return\n  w.n = 1",
    ] {
        in_consumer(body).unwrap_or_else(|e| panic!("{body}\n{e}"));
    }
}

#[test]
fn queues_are_checked() {
    for (body, says) in [
        ("asked.send(1)", "about nothing"),
        ("about.send()", "say of which row"),
        ("about.send(1)", "the place takes a row of `rows`"),
        ("await asked.send()", "`send` does not wait"),
        ("asked.publish()", "a topic only has `send`"),
        ("w.n = asked.length", "`asked` is not a value"),
        ("return refused()", "answers a request"),
        ("throw new Error(w.n)", "say why with a text"),
        ("throw new TypeError('x')", "write `throw new Error("),
        ("throw later('x')", "write `throw new Error("),
        ("throw defer()", "why is missing"),
        ("w.on = defer('x')", "write `throw defer("),
        ("w.on = lastTry(1)", "takes nothing"),
        ("throw new Error('x')\n  w.n = 1", "this never happens"),
        ("return 1", "nobody gets what a consumer returns"),
    ] {
        let line = 12 + body.matches('\n').count();
        refused(in_consumer(body), line, says);
    }
    let flow = "\nflow('f', async () => { await POST('/a') })";
    for (lines, says) in [
        ("const t = topic('t')", "nobody reads the topic 't'"),
        ("const t = topic('t', w)", "has to be a `many`"),
        (
            "consumer(w, { retries: 1 }, async () => {})",
            "`w` is not a topic",
        ),
        (
            "const t = topic('t'); consumer(t, {}, async () => {})",
            "say how many `retries`",
        ),
        (
            "const t = topic('t'); consumer(t, { retries: -1 }, async () => {})",
            "from 0 to",
        ),
        (
            "const t = topic('t'); consumer(t, { retries: 1, dlq: 1 }, async () => {})",
            "no option `dlq`",
        ),
        (
            "const t = topic('t'); consumer(t, { retries: 1 }, () => {})",
            "an `async` function",
        ),
        (
            "const t = topic('t'); consumer(t, { retries: 1 }, async (m) => {})",
            "about nothing",
        ),
        (
            "const t = topic('t'); consumer(t, async () => {})",
            "write `consumer(topic",
        ),
        (
            "const t = topic('t'); consumer(t, { retries: 1, onDeadLetter: async () => { await up() } }, async () => {})",
            "does not wait",
        ),
        (
            "const t = topic('t'); consumer(t, { retries: 1, onDeadLetter: () => { throw new Error('x') } }, async () => {})",
            "does not throw",
        ),
        (
            "const t = topic('t'); consumer(t, { retries: 1 }, async () => {}); consumer(t, { retries: 1 }, async () => {})",
            "already has a consumer",
        ),
        (
            "const p = provider('p', () => { throw new Error('x') })",
            "a provider answers",
        ),
        (
            "const t = topic('t', rows); consumer(t, { retries: 1 }, async () => {})",
            "are about a row: take it",
        ),
        (
            "const t = topic('t'); consumer(t, { retries: 1, onDeadLetter: () => w.n === 0 }, async () => {})",
            "nobody gets what `onDeadLetter` gives",
        ),
        (
            "const t = topic('t'); consumer(t, { retries: 1, onDeadLetter: (): void => { w.n = 1 } }, async () => {})",
            "leave the type out",
        ),
        (
            "never('x', () => w.on && lastTry())",
            "only a `consumer` has a last try",
        ),
        (
            "const v = one('V', { last: lastTry() })",
            "only a `consumer` has a last try",
        ),
        (
            "crashes(1, { duringProvider: lastTry() })",
            "only a `consumer` has a last try",
        ),
        ("const a = finding('a')", "say which `never`"),
        ("combined('c', [w, w], 'below zero')", "is not a mutant"),
        (
            "const a = mutant('a', 'below zero'); combined('c', [a], 'below zero')",
            "two mutants or more",
        ),
        (
            "const a = mutant('a', 'below zero'); combined('c', [a, a], 'below zero')",
            "here twice",
        ),
    ] {
        refused(top(&format!("{lines}{flow}")), 8, says);
    }
    let shared = "function no() { throw defer('x') }\nflow('f', async () => {\n  await POST('/a')\n  no()\n})";
    refused(top(shared), 10, "only a `consumer`");
    refused(
        in_flow("w.n = 1\n  throw new Error('x')"),
        11,
        "whether an error undoes it depends",
    );
    in_flow("if (w.n > 0) throw new Error('x')\n  w.n = 1").unwrap();
}

#[test]
fn when_a_message_is_taken_is_part_of_what_a_consumer_does() {
    let model = top("const early = mutant('m', 'below zero')
const asked = topic('asked')
flow('f', async () => { await POST('/a'); asked.send() })
consumer(asked, { retries: 1 }, async () => {
  await until(() => w.on || early || lastTry())
  w.n = 1
})")
    .unwrap();
    assert!(
        model.tla.contains("(((w_on \\/ M) \\/ (level = 1)))")
            || model.tla.contains("((w_on \\/ M) \\/ (level = 1))"),
        "{}",
        model.tla
    );
}

/// A loop counts once for each row, and one inside another multiplies.
#[test]
fn loops_inside_loops_are_refused_and_not_tried() {
    for body in [
        "for (const a of many100) for (const b of many100) for (const c of many100) a.k += 1",
        "if (w.on) for (const a of many100) for (const b of many100) a.k += 1",
    ] {
        let text = format!(
            "const many100 = many('M', 100, {{ k: 0 }})\nflow('f', async () => {{\n  await POST('/a')\n  {body}\n}})"
        );
        refused(top(&text), 10, "too large with everything");
    }
    let ids = (0..101)
        .map(|i| format!("'r{i}'"))
        .collect::<Vec<_>>()
        .join(", ");
    refused(
        top(&format!("const a = many('A', [{ids}], {{ k: 0 }})")),
        8,
        "at most 100",
    );
}

/// Each turn of a loop is a wait of its own.
#[test]
fn a_loop_that_waits_waits_once_for_each_row() {
    let model = in_flow("for (const r of rows) { await commit(); r.k = 1 }").unwrap();
    let (actions, _) = names_of(&model);
    assert_eq!(actions, ["F", "F_commit_1", "F_commit_2"]);
    assert!(model.tla.contains("![\"row1\"] = 1") && model.tla.contains("![\"row2\"] = 1"));
}

#[test]
fn a_trigger_is_for_a_flow_that_nothing_starts() {
    let flows = "const asks = flow('asks', async () => { await POST('/a'); w.n += 1 })
const night = flow('night', async () => { await clock('night'); w.n += 1 })
const each = flow('each', rows, async (row) => { await someone('x'); row.k = 1 })
";
    for good in [
        "trigger(night, POST('/night', { all: true }, { as: 'cron' }))",
        "trigger(night, command('node', 'night.mjs'))",
        "trigger(each, sql(\"UPDATE r SET k = 1 WHERE id = {id}\"))",
        "trigger(each, POST('/r/{id}'))",
    ] {
        assert!(top(&format!("{flows}{good}")).is_ok(), "{good}");
    }
    for (bad, says) in [
        ("trigger(asks, sql('x'))", "begins with its own request"),
        (
            "trigger(night, sql('x')); trigger(night, sql('y'))",
            "already has a trigger",
        ),
        ("trigger(night, sql('x {id}'))", "is not about a row"),
        ("trigger(each, sql(\"x '{id}'\"))", "out of the quotes"),
        (
            "trigger(night, command('node night.mjs'))",
            "write each argument apart",
        ),
        ("trigger(night, 'node')", "write `trigger("),
        ("trigger(night, sql('-- nothing'))", "write one statement"),
        (
            "trigger(night, sql('SELECT 1; SELECT 2'))",
            "write one statement",
        ),
        ("trigger(night)", "write `trigger("),
    ] {
        let why = top(&format!("{flows}{bad}")).unwrap_err();
        assert!(why.contains(says), "{bad}: {why}");
    }
}

/// `admin.POST(...)` and `POST(..., { as: 'admin' })` are the same request.
#[test]
fn who_asks_may_be_in_front() {
    let requests = |text: &str| {
        let source = Text {
            label: "x.ts".into(),
            text: format!("{HEAD}{text}"),
        };
        let (program, model, _) = compile(&source, "X".into()).unwrap();
        let triggers: Vec<_> = program.flows.iter().map(|f| &f.trigger).collect();
        (format!("{triggers:?} {:?}", program.readings), model.tla)
    };
    let file = |head: &str, ask: &str, night: &str, read: &str, each: &str| {
        requests(&format!(
            "{head}\nflow('asks', rows, async (row) => {{ await {ask}; row.k = 1 }})\n\
             const night = flow('night', async () => {{ await clock('night'); w.n += 1 }})\n\
             trigger(night, {night})\nreadFrom(w, {read})\nreadFrom(rows, {each})",
        ))
    };
    // What only tells the place in the file: the bytes, and the lines that the model quotes.
    let unplaced = |(said, tla): (String, String)| {
        let at = regex::Regex::new(r"At\(\d+\)").unwrap();
        let quotes = |l: &&str| !l.starts_with("\\* ");
        let tla: Vec<_> = tla.lines().filter(quotes).map(str::to_string).collect();
        (at.replace_all(&said, "At").into_owned(), tla)
    };
    let before = file(
        "// who",
        "POST('/a', { row }, { as: 'admin', headers: { 'x-row': row } })",
        "PUT('/n', {}, { as: 'admin' })",
        "GET('/w', { as: 'admin' })",
        "GET('/r/{id}', { headers: { 'x-who': 'test' } })",
    );
    let after = file(
        "const admin = as('admin')",
        "as('admin', { headers: { 'x-row': row } }).POST('/a', { row })",
        "admin.PUT('/n', {})",
        "admin.GET('/w')",
        "as({ headers: { 'x-who': 'test' } }).GET('/r/{id}')",
    );
    assert!(before.0.contains("persona: Some(\"admin\")"));
    assert_eq!(unplaced(before), unplaced(after));
}

#[test]
fn who_asks_is_said_once_and_well() {
    for (bad, says) in [
        ("const a = as()", "write `as('admin')`"),
        ("const a = as({})", "write `as('admin')`"),
        ("const a = as('x', { as: 'y' })", "write `as('admin')`"),
        ("const a = as('x', { to: 'bank' })", "no option `to`"),
        ("const a = as(w.n)", "who asks"),
        (
            "const a = as('x')\nreadFrom(w, a.GET('/w', { as: 'y' }))",
            "already in front",
        ),
        (
            "flow('g', async () => { await as('x').POST('/a', {}, { as: 'y' }); w.n = 1 })",
            "already in front",
        ),
        (
            "const a = as('x')\nreadFrom(w, a.POST('/w'))",
            "write `GET(",
        ),
        (
            "const a = as('x')\nflow('g', async () => { await POST('/a'); await a.POST('/b'); w.n = 1 })",
            "in its first line",
        ),
        (
            "const a = as('x')\nflow('g', async () => { await POST('/a'); w.n = a.POST('/b') })",
            "in its first line",
        ),
        (
            "const a = as('x')\nflow('g', async () => { await a.LIST('/b'); w.n = 1 })",
            "a flow begins with",
        ),
    ] {
        let why = top(bad).unwrap_err();
        assert!(why.contains(says), "{bad}: {why}");
    }
}

/// The names in `as(...)` are the ones where it is written, and not where it calls.
#[test]
fn a_local_name_does_not_change_who_asks() {
    let sent = |row: &str| {
        let text = format!(
            "{HEAD}const who = 'boss'\nconst admin = as('admin', {{ headers: {{ 'x-who': who }} }})\n\
             flow('pay', rows, async ({row}) => {{ await admin.POST('/pay', {{}}); {row}.k = 1 }})"
        );
        let label = "x.ts".into();
        let (program, ..) = compile(&Text { label, text }, "X".into()).unwrap();
        format!("{:?}", program.flows[0].trigger)
    };
    assert!(sent("who").contains("Text(\"boss\")"), "{}", sent("who"));
    assert_eq!(sent("who"), sent("row"));
}

#[test]
fn who_never_asks_is_told() {
    let warned = |uses: &str| {
        let text = format!(
            "{HEAD}const admin = as('admin')\nconst night = flow('night', async () => {{ await clock('n'); w.n += 1 }})\n{uses}"
        );
        let label = "x.ts".into();
        let (program, ..) = compile(&Text { label, text }, "X".into()).unwrap();
        let first = HEAD.len()..HEAD.len() + "const admin = as('admin')".len();
        let mut places = program.warnings.iter().map(|(at, _)| at.0 as usize);
        places.any(|at| first.contains(&at))
    };
    assert!(warned(""));
    assert!(!warned("trigger(night, admin.POST('/night'))"));
    assert!(!warned("readFrom(w, admin.GET('/w'))"));
    assert!(!warned(
        "flow('pay', async () => { await admin.POST('/pay'); w.n = 1 })"
    ));
}

/// What the checker gets has nothing of where things are in the file.
#[test]
fn a_line_that_moves_is_not_another_model() {
    let fixtures =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../anabasis/tests/fixtures/flow");
    let mut waits = 0;
    for name in [
        "booking.ts",
        "orders.ts",
        "shipping.ts",
        "stock.ts",
        "wallet.ts",
        "scenarios/shop.ts",
    ] {
        let text = std::fs::read_to_string(fixtures.join(name)).unwrap();
        let asked = |text: &str| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("x.ts");
            std::fs::write(&path, text).unwrap();
            // The name of the file is in comments of the model too.
            let label = format!("{} lines", text.lines().count());
            let file = FlowFile::load(&path, &label).unwrap();
            let all = (0..file.checks()).map(|c| {
                let control = file.control(c).map(str::to_string);
                (
                    file.modules(c),
                    file.cfg(c).to_string(),
                    control,
                    file.stops(c),
                )
            });
            all.collect::<Vec<_>>()
        };
        let before = asked(&text);
        let moved = format!("// one\n\n// two\n{}", text.replace("\n", "  // here\n\n"));
        assert_eq!(before, asked(&moved), "{name}");
        let models = before.iter().flat_map(|(modules, ..)| modules);
        for (_, tla) in models {
            assert!(!tla.contains("\\*"), "{name}: {tla}");
            waits += tla.matches("_at' = ").count();
        }
    }
    assert!(waits > 0, "some of them wait");
}
