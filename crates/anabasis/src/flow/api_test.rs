//! Reads a file of `test(...)`: calls to an API and what is expected of them, without a model.
//!
//! The file is read, never run. Its functions, constants and loops are followed here, and what is
//! left of each `test` is the same [`ReproductionSpec`] that a YAML gives: there is one engine.
//! What an answer brings is only known later, so a value of it is a place, and becomes a `save`
//! of the step when something uses it.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use oxc_allocator::Allocator;
use oxc_ast::ast as ts;
use oxc_span::GetSpan;
use regex::Regex;
use serde_json::{Value as Json, json};

use super::Text;
use super::ast::{At, Read, refuse};
use super::syntax::{at, parse};
use crate::config::ProjectConfig;
use crate::json_match::whole_placeholder;
use crate::spec::{
    BasicAuth, BytesFormat, ComputeStep, Condition, FakeProvider, HmacAlgorithm, HmacSpec,
    HttpConcurrentExpect, HttpConcurrentStep, HttpExpect, HttpMethod, HttpRequest, HttpStep,
    Includes, LogStep, MAX_REGEX_LEN, MultipartPart, RawExpect, RedisHset, RedisSeed, RedisSet,
    RedisStep, RedisWriteStep, ReproductionSpec, Requires, ResponseGroup, Role, SaveSpec,
    SleepStep, SqlFixture, SqlStep, SqlWriteStep, StatusExpect, StatusOneOf, Step, TotpSpec,
    WaitUntilStep, WholeSave,
};

/// Words of a file of tests that a flow file does not have.
pub const WORDS: &[&str] = &[
    "test", "given", "env", "sleep", "queue", "redis", "log", "form", "file", "hmac", "totp",
    "OPTIONS",
];
/// Types that only quiet the editor.
pub const TYPES: &[&str] = &["Found", "Answer", "Answers", "Value"];
/// Words that a flow file also has.
const SHARED: &[&str] = &[
    "service", "setup", "sql", "command", "provider", "together", "until", "expect", "as", "GET",
    "POST", "PUT", "PATCH", "DELETE",
];
const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

const NOT_WAITED: &str = "this needs an `await`, or it may not have happened yet";
const STRINGIFY: &str = "`JSON.stringify` only goes in an `expect` or a `given`: \
                         `expect(JSON.stringify(answer.body)).toContain('...')`";
const TWO_BRACES: &str = "a text cannot have `{{`: put a value in it with `${...}`";
const WHO: &str = "write `as('admin')`, `as('admin', { headers: { ... } })`, `as({ to: 'bank' })` or \
                   `as({ basic: ['user', 'password'] })`";

const SIZE: &str = "write `expect(answer.size).toBeGreaterThanOrEqual(60)`, or \
                    `expect(answer.body).toStartWith('%PDF')`";

const DEFAULT_WITHIN_S: u64 = 30;
/// Steps of one test: past them a loop or a function most likely repeats too much.
const MAX_STEPS: usize = 2_000;
const MAX_DEPTH: usize = 50;
const MAX_NAME: usize = 150;
/// Past it, a number of JavaScript is no longer the one that was written.
const MAX_WHOLE: f64 = 9_007_199_254_740_991.0;

/// Whether the file is one of tests: it imports `test`.
pub(crate) fn is_api_test(path: &Path) -> bool {
    if !super::is_flow(path) {
        return false;
    }
    // One that cannot be read is told as an error, and never left out of a folder.
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(e) => return e.kind() != std::io::ErrorKind::NotFound && !path.is_dir(),
    };
    let text = String::from_utf8_lossy(&text);
    let allocator = Allocator::default();
    let Ok(program) = parse(&allocator, text.trim_start_matches('\u{feff}')) else {
        static LOOKS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r#"(?s)\btest\b.*from\s*['"]anabasis['"]|from\s*['"]anabasis['"].*\btest\s*\("#,
            )
            .unwrap()
        });
        return LOOKS.is_match(&text);
    };
    let mut of_anabasis = false;
    for s in &program.body {
        let ts::Statement::ImportDeclaration(i) = s else {
            continue;
        };
        if i.source.value == "anabasis" {
            of_anabasis = true;
            let words = i.specifiers.iter().flatten();
            for s in words {
                match s {
                    ts::ImportDeclarationSpecifier::ImportSpecifier(s)
                        if s.imported.name() == "test" =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
        }
    }
    // One that forgot the import of `test`.
    let calls_test = |s: &ts::Statement| {
        let ts::Statement::ExpressionStatement(e) = s else {
            return false;
        };
        matches!(&e.expression, ts::Expression::CallExpression(c)
            if matches!(&c.callee, ts::Expression::Identifier(i) if i.name == "test"))
    };
    let elsewhere = program.body.iter().any(|s| match s {
        ts::Statement::ImportDeclaration(i) if i.source.value != "anabasis" => {
            (i.specifiers.iter().flatten()).any(|s| s.local().name == "test")
        }
        _ => false,
    });
    of_anabasis && !elsewhere && program.body.iter().any(calls_test)
}

/// The tests of a file, in its order, each held to the rules of any spec.
pub(crate) fn load(path: &Path, config: &ProjectConfig) -> Result<Vec<ReproductionSpec>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read '{}'", path.display()))?;
    let source = Text {
        label: path.display().to_string(),
        text: text.trim_start_matches('\u{feff}').to_string(),
    };
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("test");
    let specs = match read(&source, path, stem, config) {
        Ok(specs) => specs,
        Err(refusal) => bail!("{}", source.say(&refusal)),
    };
    for spec in &specs {
        spec.validate()
            .and_then(|()| spec.validate_against_config(config))
            .with_context(|| format!("{}: test '{}'", source.label, spec.title))?;
    }
    Ok(specs)
}

fn read(
    source: &Text,
    path: &Path,
    stem: &str,
    config: &ProjectConfig,
) -> Read<Vec<ReproductionSpec>> {
    let allocator = Allocator::default();
    let program = parse(&allocator, &source.text)?;
    let mut r = Reader::new(source, path, config);
    r.top(&program)?;
    let tests = std::mem::take(&mut r.tests);
    if tests.is_empty() {
        return refuse(At(0), "it has no test: `test('...', async () => { ... })`");
    }
    let mut ids = HashSet::new();
    let mut specs = Vec::new();
    for t in &tests {
        let id = match tests.len() {
            1 => stem.to_string(),
            _ => format!("{stem}.{}", slug(&t.name)),
        };
        if id.len() > MAX_NAME {
            return refuse(
                t.at,
                "this name is too long: it is also the name of a folder",
            );
        }
        if !ids.insert(id.clone()) {
            return refuse(t.at, "another test of this file has almost the same name");
        }
        specs.push(r.test(t, id)?);
    }
    Ok(specs)
}

/// The name as an id: letters, digits and `-`.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.to_lowercase().chars() {
        let c = match c {
            'á' | 'à' | 'â' | 'ã' => 'a',
            'é' | 'ê' => 'e',
            'í' => 'i',
            'ó' | 'ô' | 'õ' => 'o',
            'ú' | 'ü' => 'u',
            'ç' => 'c',
            c => c,
        };
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// The step that an answer is of, and which of its answers when they were sent together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct From {
    step: usize,
    group: usize,
}

/// A place in what a step got.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Found {
    from: From,
    part: Part,
    path: String,
    /// The piece of the text that this pattern has in its group.
    piece: Option<String>,
}

impl Found {
    fn of(from: From, part: Part, path: impl Into<String>) -> Found {
        Found {
            from,
            part,
            path: path.into(),
            piece: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Part {
    /// The body of an answer, the rows of a `sql`, or what Redis has.
    Body,
    Headers,
    Status,
    /// How many bytes the body has.
    Size,
    /// What a service wrote in its log.
    Log,
    /// `JSON.stringify(answer.body)`: a place in the body, as one text.
    Json,
}

/// Who calls, and where: `as('admin', { headers })`.
#[derive(Debug, Clone, Default)]
struct Who {
    persona: Option<String>,
    to: Option<String>,
    headers: BTreeMap<String, String>,
    basic: Option<BasicAuth>,
}

/// A look at Redis.
#[derive(Debug, Clone)]
enum Keys {
    One(String),
    Like(String),
    Queue(String, Vec<Condition>),
}

/// What was asked and not yet waited for.
#[derive(Debug, Clone)]
enum Ask {
    Http(Box<HttpRequest>),
    Sql { text: String, rows: Option<u64> },
    Redis(Keys),
    RedisWrite(Box<RedisWriteStep>),
    Log(String),
    Sleep(u64),
    Together(Vec<HttpRequest>),
    Until(Box<Step>),
}

#[derive(Clone)]
enum Value<'b, 'a> {
    /// Known now. A text may have `{{name}}`, which a step saves.
    Data(Json),
    Found(Found),
    Answer(From),
    Answers(usize),
    /// With its place in [`Reader::asked`].
    Asked(Ask, usize),
    Who(Who),
    Form(Vec<MultipartPart>),
    /// A part of a form, before the name of its field.
    File(MultipartPart),
    /// `text.match(/id=(.+)/)`, before its `[1]`.
    Matched(Found),
    /// What an `async` function gives, before its `await`.
    Later(Box<Value<'b, 'a>>),
    /// `until(() => ...)`, before what it waits for.
    Until(Ask, u64),
    /// `expect(x)`, `given(x)` and `expect(x).not`.
    Claim {
        of: Box<Value<'b, 'a>>,
        proof: bool,
        not: bool,
    },
    Program(String, Vec<String>),
    Function(Rc<Closure<'b, 'a>>),
    Nothing,
}

struct Closure<'b, 'a> {
    params: &'b ts::FormalParameters<'a>,
    body: Code<'b, 'a>,
    is_async: bool,
    scope: Rc<Scope<'b, 'a>>,
}

#[derive(Clone, Copy)]
enum Code<'b, 'a> {
    Value(&'b ts::Expression<'a>),
    Block(&'b [ts::Statement<'a>]),
}

#[derive(Default)]
struct Scope<'b, 'a> {
    names: RefCell<HashMap<String, (Value<'b, 'a>, bool)>>,
    above: Option<Rc<Scope<'b, 'a>>>,
}

type Env<'b, 'a> = Rc<Scope<'b, 'a>>;

impl<'b, 'a> Scope<'b, 'a> {
    fn inside(above: &Env<'b, 'a>) -> Env<'b, 'a> {
        Rc::new(Scope {
            names: RefCell::default(),
            above: Some(above.clone()),
        })
    }

    fn get(&self, name: &str) -> Option<Value<'b, 'a>> {
        match self.names.borrow().get(name) {
            Some((v, _)) => Some(v.clone()),
            None => self.above.as_ref()?.get(name),
        }
    }

    /// Whether it is there and changes.
    fn set(&self, name: &str, value: Value<'b, 'a>) -> bool {
        match (self.names.borrow_mut().get_mut(name), &self.above) {
            (Some((v, true)), _) => {
                *v = value;
                true
            }
            (Some(_), _) | (None, None) => false,
            (None, Some(above)) => above.set(name, value),
        }
    }
}

struct Test<'b, 'a> {
    at: At,
    name: String,
    tags: Vec<String>,
    fresh: bool,
    keep_rate_limit: bool,
    body: Rc<Closure<'b, 'a>>,
}

/// A step, and what was said of it.
struct Made {
    step: Step,
    at: At,
    proof: bool,
    given: bool,
    /// The groups whose status an `expect` said.
    said: HashSet<usize>,
}

/// Something that was asked, and how many steps the test had then.
struct Asked {
    at: At,
    waited: bool,
    steps: usize,
}

struct Reader<'b, 'a, 'c> {
    source: &'c Text,
    path: &'c Path,
    config: &'c ProjectConfig,
    imported: HashSet<String>,
    top: Env<'b, 'a>,
    requires: Requires,
    tests: Vec<Test<'b, 'a>>,
    steps: Vec<Made>,
    /// What each place is asked for as, in the test that is being read: in a text, or whole.
    saved: HashMap<(Found, bool), String>,
    /// The step that gives each of these, and the place when it is whole.
    places: HashMap<String, (From, Option<Found>)>,
    /// What was asked, and whether something waited for it.
    asked: Vec<Asked>,
    in_test: bool,
    depth: usize,
    line: At,
}

type Args<'b, 'a> = &'b [ts::Argument<'a>];

impl<'b, 'a, 'c> Reader<'b, 'a, 'c> {
    fn new(source: &'c Text, path: &'c Path, config: &'c ProjectConfig) -> Self {
        Reader {
            source,
            path,
            config,
            imported: HashSet::new(),
            top: Rc::default(),
            requires: Requires::default(),
            tests: Vec::new(),
            steps: Vec::new(),
            saved: HashMap::new(),
            places: HashMap::new(),
            asked: Vec::new(),
            in_test: false,
            depth: 0,
            line: At(0),
        }
    }

    // ---- The file ----

    fn top(&mut self, program: &'b ts::Program<'a>) -> Read<()> {
        for s in &program.body {
            if let ts::Statement::ImportDeclaration(i) = s {
                self.import(i)?;
            }
        }
        let top = self.top.clone();
        self.functions(&program.body, &top)?;
        for s in &program.body {
            let here = at(s.span());
            match s {
                ts::Statement::VariableDeclaration(v)
                    if v.kind != ts::VariableDeclarationKind::Const =>
                {
                    return refuse(
                        here,
                        "at the top of the file use `const`: a test does not change what another has",
                    );
                }
                ts::Statement::ImportDeclaration(_)
                | ts::Statement::TSTypeAliasDeclaration(_)
                | ts::Statement::FunctionDeclaration(_)
                | ts::Statement::EmptyStatement(_) => {}
                ts::Statement::VariableDeclaration(_) | ts::Statement::ExpressionStatement(_) => {
                    self.statement(s, &top)?;
                }
                _ => {
                    return refuse(
                        here,
                        "a file of tests has `const`, functions, and calls such as `service(...)`, \
                         `setup(...)` and `test(...)`",
                    );
                }
            }
        }
        self.all_waited()?;
        if self.requires.services.is_empty() {
            return refuse(At(0), "say which service answers: `service('wallet')`");
        }
        Ok(())
    }

    fn import(&mut self, i: &ts::ImportDeclaration) -> Read<()> {
        if i.source.value != "anabasis" {
            return refuse(at(i.span), "a file of tests only imports from 'anabasis'");
        }
        for s in i.specifiers.iter().flatten() {
            let here = at(s.span());
            let ts::ImportDeclarationSpecifier::ImportSpecifier(s) = s else {
                return refuse(
                    here,
                    "import the words by name: `import { test } from 'anabasis'`",
                );
            };
            let name = s.local.name.as_str();
            if s.imported.name() != name {
                return refuse(here, "the words of anabasis keep their names");
            }
            if TYPES.contains(&name) {
                continue;
            }
            if !WORDS.contains(&name) && !SHARED.contains(&name) {
                return refuse(here, format!("a file of tests has no word `{name}`"));
            }
            self.imported.insert(name.to_string());
        }
        Ok(())
    }

    /// The functions of a block may be used above the place where they are.
    fn functions(&mut self, all: &'b [ts::Statement<'a>], env: &Env<'b, 'a>) -> Read<()> {
        for s in all {
            let ts::Statement::FunctionDeclaration(f) = s else {
                continue;
            };
            let here = at(f.span);
            let (Some(id), Some(body), false) = (&f.id, &f.body, f.generator) else {
                return refuse(here, "write the function with a name and a body");
            };
            let closure = Closure {
                params: &f.params,
                body: Code::Block(&body.statements),
                is_async: f.r#async,
                scope: env.clone(),
            };
            self.name(
                here,
                &id.name,
                Value::Function(Rc::new(closure)),
                false,
                env,
            )?;
        }
        Ok(())
    }

    fn name(
        &self,
        here: At,
        name: &str,
        value: Value<'b, 'a>,
        changes: bool,
        env: &Env<'b, 'a>,
    ) -> Read<()> {
        let word = self.imported.contains(name);
        if word || (env.names.borrow_mut().insert(name.into(), (value, changes))).is_some() {
            return refuse(here, format!("the name `{name}` is already used"));
        }
        Ok(())
    }

    /// What nobody waited for may not have happened, and nothing would tell.
    fn all_waited(&mut self) -> Read<()> {
        match std::mem::take(&mut self.asked).iter().find(|a| !a.waited) {
            Some(a) => refuse(a.at, NOT_WAITED),
            None => Ok(()),
        }
    }

    fn ask<'x, 'y>(&mut self, here: At, ask: Ask) -> Value<'x, 'y> {
        self.asked.push(Asked {
            at: here,
            waited: false,
            steps: self.happened(),
        });
        Value::Asked(ask, self.asked.len() - 1)
    }

    /// Something waits for it now, and only once: a second time would send it again.
    fn waited(&mut self, here: At, id: usize) -> Read<()> {
        let happened = self.happened();
        let asked = &mut self.asked[id];
        match std::mem::replace(&mut asked.waited, true) {
            true => refuse(
                here,
                "this was already waited for: keep what it gave in a `const`, or call again",
            ),
            // JavaScript sends it at the call, and here it goes at the `await`.
            false if asked.steps != happened => refuse(
                here,
                "something else happened between this call and its `await`. Wait for it where it is \
                 called, or send them at the same moment: `await together(a, b)`",
            ),
            false => Ok(()),
        }
    }

    /// How many steps do something. A signature is only a sum.
    fn happened(&self) -> usize {
        let steps = self.steps.iter();
        steps
            .filter(|s| !matches!(s.step, Step::Compute(_)))
            .count()
    }

    fn test(&mut self, t: &Test<'b, 'a>, id: String) -> Read<ReproductionSpec> {
        self.steps.clear();
        self.saved.clear();
        self.places.clear();
        self.in_test = true;
        self.line = t.at;
        let gives = match self.call(t.at, &t.body, Vec::new())? {
            Value::Later(gives) => *gives,
            _ => return refuse(t.at, "write the test as `async () => { ... }`"),
        };
        self.not_waited(t.at, &gives)?;
        self.all_waited()?;
        let proves = self.steps.iter().any(|s| s.proof);
        let mut steps = Vec::new();
        for made in std::mem::take(&mut self.steps) {
            steps.push(finish(made)?);
        }
        if !proves {
            return refuse(
                t.at,
                "this test proves nothing: say with `expect` what has to be so",
            );
        }
        let mut requires = self.requires.clone();
        requires.fresh_environment |= t.fresh;
        requires.keep_rate_limit |= t.keep_rate_limit;
        requires.forge_origin_ip = steps.iter().any(crate::spec::step_forges_origin_ip);
        Ok(ReproductionSpec {
            id,
            title: t.name.clone(),
            source: self.source.label.clone(),
            tags: t.tags.clone(),
            requires,
            formal: None,
            steps,
        })
    }

    // ---- Statements ----

    fn block(
        &mut self,
        all: &'b [ts::Statement<'a>],
        env: &Env<'b, 'a>,
    ) -> Read<Option<Value<'b, 'a>>> {
        self.functions(all, env)?;
        for s in all {
            if let Some(v) = self.statement(s, env)? {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }

    /// What it returns, when it does.
    fn statement(
        &mut self,
        s: &'b ts::Statement<'a>,
        env: &Env<'b, 'a>,
    ) -> Read<Option<Value<'b, 'a>>> {
        let here = at(s.span());
        self.line = here;
        match s {
            ts::Statement::EmptyStatement(_) | ts::Statement::FunctionDeclaration(_) => {}
            ts::Statement::BlockStatement(b) => {
                return self.block(&b.body, &Scope::inside(env));
            }
            ts::Statement::ReturnStatement(r) => {
                return Ok(Some(match &r.argument {
                    Some(e) => self.value(e, env)?,
                    None => Value::Nothing,
                }));
            }
            ts::Statement::VariableDeclaration(v) => {
                for d in &v.declarations {
                    let Some(value) = &d.init else {
                        return refuse(at(d.span), "give it a value here");
                    };
                    let value = self.value(value, env)?;
                    let changes = v.kind == ts::VariableDeclarationKind::Let;
                    self.bind(&d.id, value, changes, env)?;
                }
            }
            ts::Statement::ExpressionStatement(e) => match &e.expression {
                ts::Expression::AssignmentExpression(a) => {
                    let (ts::AssignmentTarget::AssignmentTargetIdentifier(name), true) =
                        (&a.left, a.operator.is_assign())
                    else {
                        return refuse(here, "only a `let` changes, with `=`");
                    };
                    let value = self.value(&a.right, env)?;
                    self.kept(here, &value)?;
                    if !env.set(&name.name, value) {
                        return refuse(here, format!("`{}` is not a `let`", name.name));
                    }
                }
                e => {
                    let v = self.value(e, env)?;
                    self.not_waited(here, &v)?;
                }
            },
            ts::Statement::ForOfStatement(f) => {
                let ts::ForStatementLeft::VariableDeclaration(v) = &f.left else {
                    return refuse(here, "write `for (const one of [...]) { ... }`");
                };
                let Value::Data(Json::Array(all)) = self.value(&f.right, env)? else {
                    return refuse(
                        here,
                        "a loop goes over a list that is in this file: how many things an answer \
                         has is only known when the test runs",
                    );
                };
                for one in all {
                    let env = Scope::inside(env);
                    let one = self.back(one);
                    self.bind(&v.declarations[0].id, one, false, &env)?;
                    if self.statement(&f.body, &env)?.is_some() {
                        return refuse(here, "a loop goes to its end: there is no `return` in it");
                    }
                }
            }
            ts::Statement::ForStatement(f) => self.counting(here, f, env)?,
            ts::Statement::IfStatement(_) => {
                return refuse(
                    here,
                    "a test has one path. Write another `test` for the other",
                );
            }
            _ => {
                return refuse(
                    here,
                    "a test has `const`, `let`, `for`, calls, `expect` and `given`",
                );
            }
        }
        Ok(None)
    }

    /// `for (let i = 1; i <= 20; i++)`
    fn counting(&mut self, here: At, f: &'b ts::ForStatement<'a>, env: &Env<'b, 'a>) -> Read<()> {
        let how = "write the loop as `for (let i = 1; i <= 20; i++) { ... }`";
        let (
            Some(ts::ForStatementInit::VariableDeclaration(v)),
            Some(ts::Expression::BinaryExpression(until)),
            Some(ts::Expression::UpdateExpression(step)),
        ) = (&f.init, &f.test, &f.update)
        else {
            return refuse(here, how);
        };
        let ([d], ts::Expression::Identifier(tested), ts::UpdateOperator::Increment) =
            (v.declarations.as_slice(), &until.left, step.operator)
        else {
            return refuse(here, how);
        };
        let (ts::BindingPattern::BindingIdentifier(name), Some(first)) = (&d.id, &d.init) else {
            return refuse(here, how);
        };
        let ts::SimpleAssignmentTarget::AssignmentTargetIdentifier(raised) = &step.argument else {
            return refuse(here, how);
        };
        if tested.name != name.name || raised.name != name.name {
            return refuse(here, how);
        }
        let (Value::Data(first), Value::Data(last)) =
            (self.value(first, env)?, self.value(&until.right, env)?)
        else {
            return refuse(here, how);
        };
        let (Some(first), Some(mut last)) = (first.as_i64(), last.as_i64()) else {
            return refuse(here, how);
        };
        match until.operator {
            ts::BinaryOperator::LessThan => last -= 1,
            ts::BinaryOperator::LessEqualThan => {}
            _ => return refuse(here, how),
        }
        if last - first > MAX_STEPS as i64 {
            return refuse(here, "this loop is too long");
        }
        for i in first..=last {
            let env = Scope::inside(env);
            self.name(here, &name.name, Value::Data(json!(i)), false, &env)?;
            if self.statement(&f.body, &env)?.is_some() {
                return refuse(here, "a loop goes to its end: there is no `return` in it");
            }
        }
        Ok(())
    }

    fn bind(
        &mut self,
        p: &'b ts::BindingPattern<'a>,
        value: Value<'b, 'a>,
        changes: bool,
        env: &Env<'b, 'a>,
    ) -> Read<()> {
        let here = at(p.span());
        self.kept(here, &value)?;
        match p {
            ts::BindingPattern::BindingIdentifier(i) => {
                self.name(here, &i.name, value, changes, env)
            }
            ts::BindingPattern::ArrayPattern(a) if a.rest.is_none() => {
                for (i, one) in a.elements.iter().enumerate() {
                    if let Some(one) = one {
                        let v = self.field(at(one.span()), value.clone(), &i.to_string())?;
                        self.bind(one, v, changes, env)?;
                    }
                }
                Ok(())
            }
            ts::BindingPattern::ObjectPattern(o) if o.rest.is_none() => {
                for p in &o.properties {
                    let Some(name) = key(&p.key) else {
                        return refuse(at(p.span), "write the name of the field");
                    };
                    let v = self.field(at(p.span), value.clone(), &name)?;
                    self.bind(&p.value, v, changes, env)?;
                }
                Ok(())
            }
            _ => refuse(
                here,
                "write a name, `[one]` or `{ one }`, without `...` nor `=`",
            ),
        }
    }

    /// Refuses what has no use under a name. A request may have one, and [`Self::all_waited`] sees
    /// whether something waits for it.
    fn kept(&self, here: At, v: &Value) -> Read<()> {
        match v {
            Value::Asked(..) => Ok(()),
            v => self.not_waited(here, v),
        }
    }

    /// Refuses what does nothing without `await`.
    fn not_waited(&self, here: At, v: &Value) -> Read<()> {
        match v {
            Value::Asked(..) | Value::Later(_) => refuse(here, NOT_WAITED),
            Value::Until(..) => refuse(
                here,
                "say what it waits for: `await until(() => ...).toAnswer(200)`, or `await expect(until(() => ...)).toAnswer(200)` when it is what the test proves",
            ),
            Value::Claim { .. } => refuse(here, "say what it has to be: `.toBe(...)`"),
            _ => Ok(()),
        }
    }

    // ---- Values ----

    fn value(&mut self, e: &'b ts::Expression<'a>, env: &Env<'b, 'a>) -> Read<Value<'b, 'a>> {
        let here = at(e.span());
        let data = |v: Json| Ok(Value::Data(v));
        match e {
            ts::Expression::ParenthesizedExpression(p) => self.value(&p.expression, env),
            ts::Expression::TSAsExpression(a) => self.value(&a.expression, env),
            ts::Expression::TSSatisfiesExpression(a) => self.value(&a.expression, env),
            ts::Expression::TSNonNullExpression(a) => self.value(&a.expression, env),
            ts::Expression::BooleanLiteral(b) => data(json!(b.value)),
            ts::Expression::NullLiteral(_) => data(Json::Null),
            ts::Expression::NumericLiteral(n) if n.value.abs() > MAX_WHOLE => refuse(
                here,
                "JavaScript does not keep a number this large as it is written: send it as a text, \
                 or compare it with `::text` in a `sql`",
            ),
            ts::Expression::NumericLiteral(n) => data(number(n.value)),
            ts::Expression::UnaryExpression(u)
                if u.operator == ts::UnaryOperator::UnaryNegation =>
            {
                match self.value(&u.argument, env)? {
                    Value::Data(Json::Number(n)) => data(number(-n.as_f64().unwrap_or_default())),
                    _ => refuse(here, "only a number of this file has a `-`"),
                }
            }
            ts::Expression::StringLiteral(s) => data(json!(own_text(here, s.value.as_str())?)),
            ts::Expression::TemplateLiteral(t) => {
                let mut out = String::new();
                // Two pieces that are fine alone may have a `{{` where they meet.
                let mut join = |here: At, piece: &str| {
                    let meets = out.ends_with('{') && piece.starts_with('{');
                    if meets && !piece.starts_with("{{") {
                        return refuse(here, TWO_BRACES);
                    }
                    out.push_str(piece);
                    Ok(())
                };
                for (i, q) in t.quasis.iter().enumerate() {
                    let text = q.value.cooked.and_then(|t| t.as_str());
                    join(at(q.span), own_text(at(q.span), text)?)?;
                    if let Some(e) = t.expressions.get(i) {
                        let v = self.value(e, env)?;
                        join(at(e.span()), &self.text(at(e.span()), v)?)?;
                    }
                }
                data(json!(out))
            }
            ts::Expression::Identifier(i) => {
                if i.name == "undefined" {
                    return Ok(Value::Nothing);
                }
                match env.get(&i.name) {
                    Some(v) => Ok(v),
                    None => refuse(here, format!("there is no `{}` here", i.name)),
                }
            }
            ts::Expression::ArrayExpression(a) => {
                let mut all = Vec::new();
                for one in &a.elements {
                    let Some(one) = one.as_expression() else {
                        return refuse(at(one.span()), "write each item: no `...` and no holes");
                    };
                    let v = self.value(one, env)?;
                    all.push(self.json(at(one.span()), v)?);
                }
                data(Json::Array(all))
            }
            ts::Expression::ObjectExpression(o) => {
                let mut all = serde_json::Map::new();
                for p in &o.properties {
                    match p {
                        ts::ObjectPropertyKind::ObjectProperty(p) => {
                            let Some(name) = key(&p.key) else {
                                return refuse(at(p.span), "write `name: value`");
                            };
                            let v = self.value(&p.value, env)?;
                            let v = self.json(at(p.value.span()), v)?;
                            all.insert(name.to_string(), v);
                        }
                        ts::ObjectPropertyKind::MethodProperty(p) => {
                            return refuse(at(p.span), "write `name: value`");
                        }
                        ts::ObjectPropertyKind::SpreadProperty(p) => {
                            match self.value(&p.argument, env)? {
                                Value::Data(Json::Object(more)) => all.extend(more),
                                _ => {
                                    return refuse(
                                        at(p.span),
                                        "`...` takes an object of this file",
                                    );
                                }
                            }
                        }
                    }
                }
                data(Json::Object(all))
            }
            ts::Expression::ArrowFunctionExpression(f) => Ok(Value::Function(Rc::new(Closure {
                params: &f.params,
                body: match &f.body {
                    ts::ArrowFunctionBody::FunctionBody(b) => Code::Block(&b.statements),
                    other => Code::Value(other.to_expression()),
                },
                is_async: f.r#async,
                scope: env.clone(),
            }))),
            ts::Expression::StaticMemberExpression(m) if !m.optional => {
                let v = self.value(&m.object, env)?;
                self.field(here, v, &m.property.name)
            }
            ts::Expression::ComputedMemberExpression(m) if !m.optional => {
                let v = self.value(&m.object, env)?;
                let field = match self.value(&m.expression, env)? {
                    Value::Data(Json::String(s)) => s,
                    Value::Data(Json::Number(n)) => n.to_string(),
                    _ => return refuse(here, "between `[` and `]` goes a text or a number"),
                };
                self.field(here, v, &field)
            }
            ts::Expression::AwaitExpression(a) => {
                let v = self.value(&a.argument, env)?;
                self.wait(here, v)
            }
            ts::Expression::CallExpression(c) if !c.optional => self.called(here, c, env),
            _ => refuse(
                here,
                "this form is not part of a test: the file is read, never run",
            ),
        }
    }

    fn field(&self, here: At, v: Value<'b, 'a>, field: &str) -> Read<Value<'b, 'a>> {
        let (of, proof) = match (field, &v) {
            ("not", Value::Claim { not: true, .. }) => {
                return refuse(here, "`not` goes once");
            }
            ("not", Value::Claim { of, proof, .. }) => (Some(of.clone()), *proof),
            // Without an `expect`, it prepares.
            ("not", Value::Until(..)) => (Some(Box::new(v.clone())), false),
            _ => (None, false),
        };
        if let Some(of) = of {
            let not = true;
            return Ok(Value::Claim { of, proof, not });
        }
        self.not_waited(here, &v)?;
        let found = |from, part, path: &str| Ok(Value::Found(Found::of(from, part, path)));
        match v {
            Value::Answer(from) => match field {
                "body" => found(from, Part::Body, ""),
                "headers" => found(from, Part::Headers, ""),
                "status" => found(from, Part::Status, "status"),
                "size" => found(from, Part::Size, "size"),
                _ => refuse(
                    here,
                    "an answer has `status`, `body`, `headers` and `size`, its bytes",
                ),
            },
            Value::Matched(f) if field == "1" => Ok(Value::Found(f)),
            Value::Matched(_) => refuse(here, "take the group of the pattern: `[1]`"),
            Value::Found(f)
                if f.piece.is_some() || !matches!(f.part, Part::Body | Part::Headers) =>
            {
                refuse(here, format!("this has no `{field}`"))
            }
            Value::Found(f) => {
                named(here, field)?;
                if f.part == Part::Headers && !f.path.is_empty() {
                    return refuse(here, "a header is a text");
                }
                let path = match (f.part, f.path.as_str()) {
                    (Part::Headers, _) => field.to_ascii_lowercase(),
                    (_, "") => field.to_string(),
                    (_, path) => format!("{path}.{field}"),
                };
                found(f.from, f.part, &path)
            }
            Value::Data(Json::Object(all)) => match all.get(field) {
                Some(v) => Ok(self.back(v.clone())),
                None => refuse(here, format!("there is no `{field}` in it")),
            },
            Value::Data(Json::Array(all)) => {
                match field.parse().ok().and_then(|i: usize| all.get(i)) {
                    Some(v) => Ok(self.back(v.clone())),
                    None => refuse(here, format!("the list has no `{field}`")),
                }
            }
            Value::Answers(_) => refuse(
                here,
                "answers of a `together` are told apart by what they say: \
                 `answers.find((r) => r.status === 201)`",
            ),
            _ => refuse(here, format!("this has no `{field}`")),
        }
    }

    /// What was put in an object or in a list, as it was before.
    fn back(&self, v: Json) -> Value<'b, 'a> {
        match v.as_str().and_then(|t| self.places.get(t)) {
            Some((_, Some(found))) => Value::Found(found.clone()),
            _ => Value::Data(v),
        }
    }

    /// What this place is asked for as: `whole`, with its type, or as a piece of a text.
    fn save(&mut self, here: At, f: &Found, whole: bool) -> Read<String> {
        let whole = whole && f.piece.is_none();
        let key = (f.clone(), whole);
        if let Some(says) = self.saved.get(&key) {
            return Ok(says.clone());
        }
        if f.part == Part::Json {
            return refuse(here, STRINGIFY);
        }
        if f.part != Part::Body {
            return refuse(
                here,
                "only what is in the body of an answer can be used later",
            );
        }
        let last = f.path.rsplit('.').find(|p| p.parse::<usize>().is_err());
        let name = self.free_name(last.unwrap_or("value"), f.from.step);
        let saves = match step_in(&mut self.steps[f.from.step].step) {
            Step::Http(s) => &mut s.save,
            Step::Sql(s) => &mut s.save,
            Step::Redis(s) => &mut s.save,
            Step::HttpConcurrent(s) => &mut s.expect.responses[f.from.group].save,
            _ => return refuse(here, "nothing can be taken from this"),
        };
        let path = f.path.clone();
        let (says, save) = match &f.piece {
            _ if whole => (
                whole_placeholder(&name),
                SaveSpec::Whole(WholeSave {
                    whole: path,
                    as_text: false,
                    piece: None,
                }),
            ),
            piece => (
                format!("{{{{{name}}}}}"),
                SaveSpec::Whole(WholeSave {
                    whole: path,
                    as_text: true,
                    piece: piece.clone(),
                }),
            ),
        };
        saves.insert(name, save);
        self.saved.insert(key, says.clone());
        let place = whole.then(|| f.clone());
        self.places.insert(says.clone(), (f.from, place));
        Ok(says)
    }

    /// A name that nothing of this test is saved as.
    fn free_name(&self, field: &str, step: usize) -> String {
        let clean: String = (field.chars())
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let mut name = format!("v_{clean}_{}", step + 1);
        while self.places.contains_key(&format!("{{{{{name}}}}}"))
            || self.places.contains_key(&whole_placeholder(&name))
        {
            name.push('x');
        }
        name
    }

    /// A value to send or to compare with.
    fn json(&mut self, here: At, v: Value<'b, 'a>) -> Read<Json> {
        self.not_waited(here, &v)?;
        match v {
            Value::Data(v) => Ok(v),
            Value::Found(f) => Ok(json!(self.save(here, &f, true)?)),
            Value::Answer(_) | Value::Answers(_) => {
                refuse(here, "say what of the answer: `answer.body.id`")
            }
            _ => refuse(here, "this is not a value"),
        }
    }

    fn text(&mut self, here: At, v: Value<'b, 'a>) -> Read<String> {
        if let Value::Found(f) = v {
            return self.save(here, &f, false);
        }
        match self.json(here, v)? {
            Json::String(s) => Ok(s),
            Json::Object(_) | Json::Array(_) => refuse(here, "this does not go in a text"),
            other => Ok(other.to_string()),
        }
    }

    /// The fields of an object, each one a text.
    fn texts(
        &mut self,
        here: At,
        all: serde_json::Map<String, Json>,
    ) -> Read<BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        for (name, v) in all {
            let v = match self.back(v) {
                Value::Data(Json::String(v)) => v,
                Value::Found(f) => self.save(here, &f, false)?,
                _ => return refuse(here, format!("`{name}` has to be a text")),
            };
            out.insert(name, v);
        }
        Ok(out)
    }

    // ---- Calls ----

    fn call(
        &mut self,
        here: At,
        f: &Rc<Closure<'b, 'a>>,
        args: Vec<Value<'b, 'a>>,
    ) -> Read<Value<'b, 'a>> {
        if self.depth == MAX_DEPTH {
            return refuse(here, "this function calls itself, and never ends");
        }
        if f.params.rest.is_some() || f.params.items.len() != args.len() {
            let n = f.params.items.len();
            return refuse(here, format!("this function takes {n} values"));
        }
        let env = Scope::inside(&f.scope);
        for (p, v) in f.params.items.iter().zip(args) {
            if p.initializer.is_some() || p.optional {
                return refuse(
                    at(p.span),
                    "a parameter is always given: no default, no `?`",
                );
            }
            self.bind(&p.pattern, v, false, &env)?;
        }
        let line = self.line;
        self.depth += 1;
        let v = match f.body {
            Code::Value(e) => self.value(e, &env)?,
            Code::Block(all) => self.block(all, &env)?.unwrap_or(Value::Nothing),
        };
        self.depth -= 1;
        self.line = line;
        Ok(match f.is_async {
            true => Value::Later(Box::new(v)),
            false => v,
        })
    }

    fn called(
        &mut self,
        here: At,
        c: &'b ts::CallExpression<'a>,
        env: &Env<'b, 'a>,
    ) -> Read<Value<'b, 'a>> {
        if let ts::Expression::StaticMemberExpression(m) = &c.callee
            && !m.optional
        {
            let name = m.property.name.as_str();
            if matches!(&m.object, ts::Expression::Identifier(i) if i.name == "redis")
                && env.get("redis").is_none()
            {
                self.known(here, "redis")?;
                let args = self.values(&c.arguments, env)?;
                return self.redis(here, name, args);
            }
            if matches!(&m.object, ts::Expression::Identifier(i) if i.name == "JSON")
                && env.get("JSON").is_none()
            {
                let args = self.values(&c.arguments, env)?;
                return match (name, <[Value; 1]>::try_from(args)) {
                    ("stringify", Ok([Value::Found(f)]))
                        if f.part == Part::Body && f.piece.is_none() =>
                    {
                        let part = Part::Json;
                        Ok(Value::Found(Found { part, ..f }))
                    }
                    _ => refuse(here, STRINGIFY),
                };
            }
            let v = self.value(&m.object, env)?;
            return match v {
                Value::Who(who) if METHODS.contains(&name) => {
                    let args = self.values(&c.arguments, env)?;
                    let sent = self.request(here, name, who, args)?;
                    Ok(self.ask(here, Ask::Http(Box::new(sent))))
                }
                Value::Found(f) if name == "match" => pattern(here, f, &c.arguments),
                Value::Claim { .. } | Value::Until(..) => {
                    self.matcher(here, v, name, &c.arguments, env)
                }
                Value::Answers(step) if name == "find" => self.find(here, step, &c.arguments),
                _ => refuse(here, format!("this has no `{name}(...)`")),
            };
        }
        let ts::Expression::Identifier(name) = &c.callee else {
            return refuse(here, "call a function by its name");
        };
        let name = name.name.as_str();
        if env.get(name).is_none() {
            if self.imported.contains(name) {
                return self.word(here, name, &c.arguments, env);
            }
            self.known(here, name)?;
        }
        let args = self.values(&c.arguments, env)?;
        match env.get(name) {
            Some(Value::Function(f)) => self.call(here, &f, args),
            _ => refuse(here, format!("there is no function `{name}`")),
        }
    }

    /// Refuses a word that the file does not import.
    fn known(&self, here: At, name: &str) -> Read<()> {
        let is_word = WORDS.contains(&name) || SHARED.contains(&name);
        match is_word && !self.imported.contains(name) {
            true => refuse(
                here,
                format!("import `{name}`: `import {{ {name} }} from 'anabasis'`"),
            ),
            false => Ok(()),
        }
    }

    fn values(&mut self, args: Args<'b, 'a>, env: &Env<'b, 'a>) -> Read<Vec<Value<'b, 'a>>> {
        let mut all = Vec::new();
        for a in args {
            let Some(e) = a.as_expression() else {
                return refuse(at(a.span()), "write each argument: no `...`");
            };
            all.push(self.value(e, env)?);
        }
        Ok(all)
    }

    fn word(
        &mut self,
        here: At,
        name: &str,
        args: Args<'b, 'a>,
        env: &Env<'b, 'a>,
    ) -> Read<Value<'b, 'a>> {
        let only_top = ["test", "service", "env", "setup", "provider"].contains(&name);
        if only_top && self.in_test {
            return refuse(here, format!("`{name}` goes at the top of the file"));
        }
        if name == "form" {
            return self.form(here, args, env);
        }
        let mut all = self.values(args, env)?;
        match name {
            _ if METHODS.contains(&name) => {
                let sent = self.request(here, name, Who::default(), all)?;
                return Ok(self.ask(here, Ask::Http(Box::new(sent))));
            }
            "as" => return self.who(here, all),
            "file" => return self.file(here, all),
            "hmac" | "totp" => return self.compute(here, name, all),
            "expect" | "given" => {
                let Ok([of]) = <[Value; 1]>::try_from(all) else {
                    return refuse(here, format!("write `{name}(answer)`"));
                };
                if let ("expect", Value::Until(..)) = (name, &of) {
                    return Ok(Value::Claim {
                        of: Box::new(of),
                        proof: true,
                        not: false,
                    });
                }
                if matches!(of, Value::Until(..)) {
                    return refuse(here, "an `until` alone already prepares: leave `given` out");
                }
                self.not_waited(here, &of)?;
                if !matches!(of, Value::Found(_) | Value::Answer(_) | Value::Answers(_)) {
                    return refuse(
                        here,
                        "this does not come from the service, so it proves nothing",
                    );
                }
                return Ok(Value::Claim {
                    of: Box::new(of),
                    proof: name == "expect",
                    not: false,
                });
            }
            "together" => {
                let mut requests = Vec::new();
                for v in all {
                    match v {
                        Value::Asked(Ask::Http(r), id) => {
                            self.waited(here, id)?;
                            requests.push(*r);
                        }
                        _ => {
                            return refuse(
                                here,
                                "a `together` takes requests, each without `await`",
                            );
                        }
                    }
                }
                return Ok(self.ask(here, Ask::Together(requests)));
            }
            _ => {}
        }
        let how = |says: &str| refuse(here, format!("write `{says}`"));
        match (name, all.as_mut_slice()) {
            ("sql", [Value::Data(Json::String(text)), more @ ..]) => {
                let rows = match more {
                    [] => None,
                    [Value::Data(o)] if only(o, &["rows"]) && o["rows"].is_u64() => {
                        o["rows"].as_u64()
                    }
                    _ => return how("sql('UPDATE ...', { rows: 1 })"),
                };
                let text = std::mem::take(text);
                Ok(self.ask(here, Ask::Sql { text, rows }))
            }
            ("sleep", [Value::Data(Json::String(time))]) => match seconds(time) {
                Some(s) => Ok(self.ask(here, Ask::Sleep(s))),
                None => how("sleep('12s')"),
            },
            ("log", [Value::Data(Json::String(service))]) => {
                let has_log = |c: &ProjectConfig| Some(c.services.get(service)?.log_file.is_some());
                match has_log(self.config) {
                    Some(true) => Ok(self.ask(here, Ask::Log(std::mem::take(service)))),
                    Some(false) => refuse(
                        here,
                        format!("anabasis.yaml does not say the `log_file` of '{service}'"),
                    ),
                    None => refuse(here, format!("there is no service '{service}'")),
                }
            }
            ("queue", [Value::Data(Json::String(name)), more @ ..]) => {
                let mut filter = Vec::new();
                match more {
                    [] => {}
                    [Value::Data(Json::Object(having))] => {
                        flatten(here, "", std::mem::take(having), &mut filter)?;
                    }
                    _ => return how("queue('mail', { data: { to: 'ana@shop.test' } })"),
                }
                let name = std::mem::take(name);
                Ok(self.ask(here, Ask::Redis(Keys::Queue(name, filter))))
            }
            ("until", [Value::Function(f), more @ ..]) => {
                let within = match more {
                    [] => Some(DEFAULT_WITHIN_S),
                    [Value::Data(o)] if only(o, &["within"]) => {
                        o["within"].as_str().and_then(seconds)
                    }
                    _ => None,
                };
                let Some(within) = within else {
                    return how("until(() => ..., { within: '30s' })");
                };
                let f = f.clone();
                let before = self.steps.len();
                let gives = self.call(here, &f, Vec::new())?;
                if self.steps.len() != before {
                    return refuse(
                        here,
                        "an `until` repeats only its request: make the code or the signature before it",
                    );
                }
                match gives {
                    Value::Asked(
                        ask @ (Ask::Http(_)
                        | Ask::Redis(_)
                        | Ask::Log(_)
                        | Ask::Sql { rows: None, .. }),
                        id,
                    ) => {
                        self.waited(here, id)?;
                        Ok(Value::Until(ask, within))
                    }
                    _ => how("until(() => GET('/orders/1')).toAnswer(200, { status: 'PAID' })"),
                }
            }
            ("command", [Value::Data(Json::String(program)), args @ ..]) => {
                let mut texts = Vec::new();
                for a in args.iter() {
                    texts.push(self.text(here, a.clone())?);
                }
                Ok(Value::Program(program.clone(), texts))
            }
            ("service", names) => {
                for v in names {
                    let service = self.text(here, v.clone())?;
                    if !self.config.services.contains_key(&service) {
                        let known: Vec<_> = self.config.services.keys().cloned().collect();
                        let known = known.join(", ");
                        let says =
                            format!("there is no service '{service}': anabasis.yaml has {known}");
                        return refuse(here, says);
                    }
                    self.requires.services.push(service);
                }
                Ok(Value::Nothing)
            }
            ("env", [Value::Data(Json::Object(vars))]) => {
                let vars = std::mem::take(vars);
                let flags = self.config.env_guard.flag_prefix.as_deref();
                for (name, v) in self.texts(here, vars)? {
                    let to = match flags.is_some_and(|f| name.starts_with(f)) {
                        true => &mut self.requires.flags,
                        false => &mut self.requires.env,
                    };
                    if to.insert(name.clone(), v).is_some() {
                        return refuse(here, format!("`{name}` is here twice"));
                    }
                }
                Ok(Value::Nothing)
            }
            ("setup", [Value::Data(Json::String(file))]) => {
                let from = self.path.parent().unwrap_or(Path::new("")).join(&*file);
                match self.requires.add_setup(&from) {
                    Ok(()) => Ok(Value::Nothing),
                    Err(e) => refuse(here, format!("{e:#}")),
                }
            }
            ("setup", [Value::Asked(Ask::RedisWrite(step), id)]) => {
                self.waited(here, *id)?;
                let Some(RedisSet { key, value, ttl_ms }) = step.set.take() else {
                    return how("setup(redis.set('key', 'value'))");
                };
                let ttl_s = match ttl_ms {
                    Some(ms) if ms % 1000 != 0 => {
                        return refuse(here, "here the time is in whole seconds: `ttlMs: 60000`");
                    }
                    ms => ms.map(|ms| ms / 1000),
                };
                self.requires.redis.push(RedisSeed { key, value, ttl_s });
                Ok(Value::Nothing)
            }
            ("setup", [Value::Asked(Ask::Sql { text, rows: None }, id)]) => {
                self.waited(here, *id)?;
                self.requires.fixtures.push(SqlFixture {
                    name: self.step_name(),
                    sql: std::mem::take(text),
                });
                Ok(Value::Nothing)
            }
            (
                "provider",
                [
                    Value::Data(Json::String(name)),
                    Value::Program(script, args),
                    more @ ..,
                ],
            ) if one_object(more) => {
                let mut fake = FakeProvider {
                    name: name.clone(),
                    script: script.clone(),
                    args: args.clone(),
                    env: BTreeMap::new(),
                    env_var: None,
                };
                if let [Value::Data(Json::Object(more))] = more {
                    for (field, v) in std::mem::take(more) {
                        match (field.as_str(), v) {
                            ("standsFor", Json::String(var)) => fake.env_var = Some(var),
                            ("env", Json::Object(vars)) => fake.env = self.texts(here, vars)?,
                            _ => {
                                return how(
                                    "provider('bank', command('bank.mjs', '{port}'), { standsFor: 'BANK_URL' })",
                                );
                            }
                        }
                    }
                }
                self.requires.providers.push(fake);
                Ok(Value::Nothing)
            }
            (
                "test",
                [
                    Value::Data(Json::String(name)),
                    more @ ..,
                    Value::Function(body),
                ],
            ) if one_object(more) => {
                let (mut tags, mut fresh, mut keep_rate_limit) = (Vec::new(), false, false);
                if let [Value::Data(Json::Object(o))] = more {
                    for (field, v) in o.iter() {
                        match (field.as_str(), v) {
                            ("tags", Json::Array(all)) => {
                                let texts = all.iter().map(|t| t.as_str().map(str::to_string));
                                let Some(texts) = texts.collect() else {
                                    return refuse(here, "each tag is a text");
                                };
                                tags = texts;
                            }
                            ("fresh", Json::Bool(b)) => fresh = *b,
                            ("keepRateLimit", Json::Bool(b)) => keep_rate_limit = *b,
                            _ => {
                                let why = "a test takes `tags`, `fresh` and `keepRateLimit`";
                                return refuse(here, why);
                            }
                        }
                    }
                }
                self.tests.push(Test {
                    at: here,
                    name: name.clone(),
                    tags,
                    fresh,
                    keep_rate_limit,
                    body: body.clone(),
                });
                Ok(Value::Nothing)
            }
            _ => refuse(here, format!("`{name}` is not used like this")),
        }
    }

    /// `as('admin', { headers: { ... } })`: who calls, where, and what goes with each request.
    fn who(&mut self, here: At, mut all: Vec<Value<'b, 'a>>) -> Read<Value<'b, 'a>> {
        let mut who = Who::default();
        let options = match all.as_mut_slice() {
            [Value::Data(Json::String(name))] => {
                who.persona = Some(std::mem::take(name));
                serde_json::Map::new()
            }
            [
                Value::Data(Json::String(name)),
                Value::Data(Json::Object(options)),
            ] => {
                who.persona = Some(std::mem::take(name));
                std::mem::take(options)
            }
            [Value::Data(Json::Object(options))] if !options.is_empty() => std::mem::take(options),
            _ => return refuse(here, WHO),
        };
        if let Some(name) = &who.persona
            && !self.config.personas.contains_key(name)
        {
            return refuse(here, format!("anabasis.yaml has no persona '{name}'"));
        }
        for (field, v) in options {
            match (field.as_str(), v) {
                ("to", Json::String(name)) => who.to = Some(name),
                ("headers", Json::Object(all)) => {
                    let all = self.texts(here, all)?.into_iter();
                    who.headers = all.map(|(k, v)| (k.to_ascii_lowercase(), v)).collect();
                }
                ("basic", Json::Array(both)) => {
                    let mut texts = Vec::new();
                    for v in both {
                        let v = self.back(v);
                        texts.push(self.text(here, v)?);
                    }
                    let Ok([username, password]) = <[String; 2]>::try_from(texts) else {
                        return refuse(here, "write `basic: ['user', 'password']`");
                    };
                    who.basic = Some(BasicAuth { username, password });
                }
                _ => return refuse(here, WHO),
            }
        }
        Ok(Value::Who(who))
    }

    /// `POST(path, body)`. Who calls goes in front.
    fn request(
        &mut self,
        here: At,
        method: &str,
        who: Who,
        args: Vec<Value<'b, 'a>>,
    ) -> Read<HttpRequest> {
        let has_body = !["GET", "OPTIONS"].contains(&method);
        let (path, body) = match <[Value; 1]>::try_from(args) {
            Ok([path]) => (path, None),
            Err(args) => match <[Value; 2]>::try_from(args) {
                Ok([path, body]) if has_body => (path, Some(body)),
                Err(none) if none.is_empty() => {
                    return refuse(here, format!("write `{method}('/orders')`"));
                }
                _ => {
                    let body = if has_body { ", body" } else { "" };
                    return refuse(
                        here,
                        format!(
                            "a request takes its path{}. Who calls goes in front: \
                             `as('admin', {{ headers: {{ ... }} }}).{method}('/orders'{body})`",
                            if has_body { " and its body" } else { "" }
                        ),
                    );
                }
            },
        };
        let mut r = HttpRequest {
            service: None,
            provider: None,
            method: match method {
                "GET" => HttpMethod::Get,
                "POST" => HttpMethod::Post,
                "PUT" => HttpMethod::Put,
                "PATCH" => HttpMethod::Patch,
                "OPTIONS" => HttpMethod::Options,
                _ => HttpMethod::Delete,
            },
            path: self.text(here, path)?,
            persona: who.persona,
            headers: who.headers,
            body: None,
            body_text: None,
            multipart: None,
            basic: who.basic,
        };
        match body {
            None => {}
            Some(Value::Form(parts)) => r.multipart = Some(parts),
            // Sent as it is: a text, or the JSON of what an answer had.
            Some(v @ (Value::Found(_) | Value::Data(Json::String(_)))) => {
                r.body_text = Some(self.text(here, v)?);
            }
            Some(v) => r.body = Some(self.json(here, v)?),
        }
        let of_persona = (r.persona.as_ref()).and_then(|p| self.config.personas.get(p));
        r.service = of_persona.and_then(|p| p.service.clone());
        if let Some(to) = who.to {
            if self.config.services.contains_key(&to) {
                r.service = Some(to);
            } else if self.requires.providers.iter().any(|p| p.name == to) {
                (r.service, r.provider) = (None, Some(to));
            } else {
                return refuse(here, format!("there is no service nor provider '{to}'"));
            }
        }
        if r.service.is_none() && r.provider.is_none() {
            r.service = self.requires.services.first().cloned();
        }
        Ok(r)
    }

    /// `form({ kind: 'photo', file: file('photo.png') })`
    fn form(&mut self, here: At, args: Args<'b, 'a>, env: &Env<'b, 'a>) -> Read<Value<'b, 'a>> {
        let how = "write the fields here: `form({ kind: 'photo', file: file('photo.png') })`";
        let [ts::Argument::ObjectExpression(o)] = args else {
            return refuse(here, how);
        };
        let mut parts = Vec::new();
        for p in &o.properties {
            let ts::ObjectPropertyKind::ObjectProperty(p) = p else {
                return refuse(at(p.span()), how);
            };
            let Some(field) = key(&p.key) else {
                return refuse(at(p.span), how);
            };
            let there = at(p.value.span());
            let mut part = match self.value(&p.value, env)? {
                Value::File(part) => part,
                v => MultipartPart {
                    value: Some(self.text(there, v)?),
                    ..no_part()
                },
            };
            part.field = field;
            parts.push(part);
        }
        Ok(Value::Form(parts))
    }

    /// `file('photo.png')`, or `file({ name: 'a.txt', text: 'hello' })`
    fn file(&mut self, here: At, mut all: Vec<Value<'b, 'a>>) -> Read<Value<'b, 'a>> {
        let how = "write `file('photo.png', { type: 'image/png' })` or `file({ name: 'a.txt', \
                   text: 'hello' })`, with `text` or `base64`";
        let mut part = no_part();
        let options = match all.as_mut_slice() {
            [Value::Data(Json::String(path)), more @ ..] => {
                fixed(here, path)?;
                part.file = Some(std::mem::take(path));
                match more {
                    [] => serde_json::Map::new(),
                    [Value::Data(Json::Object(o))] => std::mem::take(o),
                    _ => return refuse(here, how),
                }
            }
            [Value::Data(Json::Object(o))]
                if o.contains_key("name") && o.contains_key("text") != o.contains_key("base64") =>
            {
                std::mem::take(o)
            }
            _ => return refuse(here, how),
        };
        for (field, v) in self.texts(here, options)? {
            let to = match (field.as_str(), &part.file) {
                ("name", _) => &mut part.filename,
                ("type", _) => &mut part.content_type,
                ("text", None) => &mut part.content,
                ("base64", None) => &mut part.content_base64,
                _ => return refuse(here, how),
            };
            if field != "text" {
                fixed(here, &v)?;
            }
            *to = Some(v);
        }
        Ok(Value::File(part))
    }

    /// `hmac('sha256', secret, message)` and `totp(secret)`, made when the test gets there.
    fn compute(&mut self, here: At, word: &str, all: Vec<Value<'b, 'a>>) -> Read<Value<'b, 'a>> {
        let mut texts = Vec::new();
        for v in all {
            texts.push(self.text(here, v)?);
        }
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let (mut hmac, mut totp) = (None, None);
        match (word, texts.as_slice()) {
            ("totp", [secret]) if crate::env_guard::is_single_var(secret) => {
                let secret = secret.to_string();
                totp = Some(TotpSpec { secret });
            }
            ("totp", _) => {
                return refuse(
                    here,
                    "write `totp(answer.body.secret)`, with what the service gave",
                );
            }
            (_, [algorithm, secret, message, format @ ..]) if format.len() < 2 => {
                let algorithm = match *algorithm {
                    "sha1" => HmacAlgorithm::Sha1,
                    "sha256" => HmacAlgorithm::Sha256,
                    "sha512" => HmacAlgorithm::Sha512,
                    _ => return refuse(here, "`hmac` has 'sha1', 'sha256' and 'sha512'"),
                };
                let format = match format {
                    [] | ["hex"] => BytesFormat::Hex,
                    ["base64"] => BytesFormat::Base64,
                    ["base64url"] => BytesFormat::Base64url,
                    _ => return refuse(here, "`hmac` gives 'hex', 'base64' or 'base64url'"),
                };
                hmac = Some(HmacSpec {
                    algorithm,
                    secret: secret.to_string(),
                    message: message.to_string(),
                    format,
                });
            }
            _ => return refuse(here, "write `hmac('sha256', secret, message)`"),
        }
        let save = self.free_name(word, self.steps.len());
        let step = ComputeStep {
            name: self.step_name(),
            hmac,
            totp,
            basic: None,
            save: save.clone(),
        };
        let from = self.push(here, Step::Compute(step))?;
        let says = format!("{{{{{save}}}}}");
        self.places.insert(says.clone(), (from, None));
        Ok(Value::Data(json!(says)))
    }

    /// `redis.get(key)` and the others.
    fn redis(&mut self, here: At, name: &str, mut all: Vec<Value<'b, 'a>>) -> Read<Value<'b, 'a>> {
        let mut step = RedisWriteStep {
            name: String::new(),
            role: Role::Setup,
            delete: None,
            delete_pattern: None,
            set: None,
            hset: None,
            deleted: None,
            observe: None,
        };
        let how = |says: &str| refuse(here, format!("write `redis.{says}`"));
        if all.is_empty() {
            return how("get('key')");
        }
        let first = all.remove(0);
        if let ("delete", Value::Data(Json::Array(keys))) = (name, &first) {
            let mut texts = Vec::new();
            for k in keys.clone() {
                let k = self.back(k);
                texts.push(self.text(here, k)?);
            }
            step.delete = Some(texts);
        } else {
            let key = self.text(here, first)?;
            match (name, all.as_mut_slice()) {
                ("get", []) => return Ok(self.ask(here, Ask::Redis(Keys::One(key)))),
                ("keys", []) => return Ok(self.ask(here, Ask::Redis(Keys::Like(key)))),
                ("set", [_] | [_, Value::Data(Json::Object(_))]) => {
                    let ttl_ms = match all.get(1) {
                        Some(Value::Data(o)) if only(o, &["ttlMs"]) && o["ttlMs"].is_u64() => {
                            o["ttlMs"].as_u64()
                        }
                        Some(_) => return how("set('key', 'value', { ttlMs: 60000 })"),
                        None => None,
                    };
                    let value = self.json(here, all.swap_remove(0))?;
                    step.set = Some(RedisSet { key, value, ttl_ms });
                }
                ("hset", [_, _]) => {
                    let value = self.json(here, all.remove(1))?;
                    let field = self.text(here, all.remove(0))?;
                    step.hset = Some(RedisHset { key, field, value });
                }
                ("delete", _) if key.contains('*') => step.delete_pattern = Some(key),
                ("delete", _) => step.delete = Some(vec![key]),
                ("set", _) => return how("set('key', 'value')"),
                ("hset", _) => return how("hset('key', 'field', 'value')"),
                ("get" | "keys", _) => return how(&format!("{name}('key')")),
                _ => {
                    return refuse(
                        here,
                        "`redis` has `get`, `keys`, `set`, `hset` and `delete`",
                    );
                }
            }
        }
        if name == "delete" {
            step.deleted = match all.as_slice() {
                [] => None,
                [Value::Data(o)] if only(o, &["keys"]) && o["keys"].is_u64() => o["keys"].as_u64(),
                _ => return how("delete('cart:*', { keys: 2 })"),
            };
        } else if step.delete.is_some() {
            return how(&format!("{name}('key')"));
        }
        Ok(self.ask(here, Ask::RedisWrite(Box::new(step))))
    }

    // ---- Steps ----

    /// The comment right above the line, or the line itself.
    fn step_name(&self) -> String {
        let place = self.source.place(self.line);
        let above = (place.line.checked_sub(2)).and_then(|n| self.source.text.lines().nth(n));
        let says = match above.and_then(|l| l.trim().strip_prefix("//")) {
            Some(comment) if !comment.trim().is_empty() => comment.trim(),
            _ => place.text.trim(),
        };
        format!("line {}: {}", place.line, says.replace("{{", "{ {"))
    }

    fn push(&mut self, here: At, step: Step) -> Read<From> {
        if !self.in_test {
            return refuse(here, "a call to the service goes inside a `test`");
        }
        if self.steps.len() == MAX_STEPS {
            return refuse(here, format!("a test has at most {MAX_STEPS} steps"));
        }
        self.steps.push(Made {
            step,
            at: self.line,
            proof: false,
            given: false,
            said: HashSet::new(),
        });
        Ok(From {
            step: self.steps.len() - 1,
            group: 0,
        })
    }

    fn wait(&mut self, here: At, v: Value<'b, 'a>) -> Read<Value<'b, 'a>> {
        let ask = match v {
            Value::Later(v) => {
                return match *v {
                    v @ (Value::Asked(..) | Value::Later(_)) => self.wait(here, v),
                    v => {
                        self.not_waited(here, &v)?;
                        Ok(v)
                    }
                };
            }
            Value::Asked(ask, id) => {
                self.waited(here, id)?;
                ask
            }
            v => {
                self.not_waited(here, &v)?;
                return refuse(here, "there is nothing to wait for here");
            }
        };
        let name = self.step_name();
        match ask {
            Ask::Http(r) => Ok(Value::Answer(self.push(here, http(name, *r))?)),
            Ask::Sleep(seconds) => {
                self.push(here, Step::Sleep(SleepStep { name, seconds }))?;
                Ok(Value::Nothing)
            }
            Ask::Sql { text, rows } if writes(&text) => {
                let step = SqlWriteStep {
                    name,
                    role: Role::Setup,
                    statement: text,
                    rows,
                    observe: None,
                };
                self.push(here, Step::SqlWrite(step))?;
                Ok(Value::Nothing)
            }
            Ask::Sql { rows: Some(_), .. } => refuse(
                here,
                "`rows` is for a statement that writes: use `expect(...).toEqual([...])`",
            ),
            Ask::Sql { text, .. } => {
                let from = self.push(here, sql(name, text))?;
                Ok(self.seen(from))
            }
            Ask::Redis(keys) => {
                let from = self.push(here, redis(name, keys))?;
                Ok(self.seen(from))
            }
            Ask::Log(service) => {
                let from = self.push(here, log(name, service))?;
                Ok(self.seen(from))
            }
            Ask::RedisWrite(step) => {
                self.push(here, Step::RedisWrite(RedisWriteStep { name, ..*step }))?;
                Ok(Value::Nothing)
            }
            Ask::Together(requests) => {
                let step = HttpConcurrentStep {
                    name,
                    role: Role::Setup,
                    requests,
                    expect: HttpConcurrentExpect {
                        status: success(),
                        counts: BTreeMap::new(),
                        body: Vec::new(),
                        responses: Vec::new(),
                    },
                    interleave: None,
                    observe: None,
                };
                let from = self.push(here, Step::HttpConcurrent(step))?;
                Ok(Value::Answers(from.step))
            }
            // Its step is in place since the matcher, which had to say something of it.
            Ask::Until(step) => {
                let proof = step.role() == Role::Proof;
                let from = self.push(here, *step)?;
                let made = &mut self.steps[from.step];
                made.said.insert(0);
                (made.proof, made.given) = (proof, !proof);
                Ok(self.seen(from))
            }
        }
    }

    /// What this step gives to look at.
    fn seen(&self, from: From) -> Value<'b, 'a> {
        let (part, path) = match step_ref(&self.steps[from.step].step) {
            Step::Http(_) => return Value::Answer(from),
            Step::Log(_) => (Part::Log, ""),
            Step::Redis(r) if r.queue.is_some() => (Part::Body, "jobs"),
            Step::Redis(r) if r.keys.is_some() => (Part::Body, "keys"),
            _ => (Part::Body, ""),
        };
        Value::Found(Found::of(from, part, path))
    }

    /// `answers.find((r) => r.status === 201)`
    fn find(&mut self, here: At, step: usize, args: Args<'b, 'a>) -> Read<Value<'b, 'a>> {
        let status = match args {
            [ts::Argument::ArrowFunctionExpression(f)] => found_status(f),
            _ => None,
        };
        let Some(status) = status else {
            return refuse(here, "write `answers.find((r) => r.status === 201)`");
        };
        let Step::HttpConcurrent(s) = &mut self.steps[step].step else {
            unreachable!("only a `together` has answers")
        };
        let groups = &mut s.expect.responses;
        let is =
            |g: &ResponseGroup| matches!(g.status, Some(StatusExpect::Single(s)) if s == status);
        let group = groups.iter().position(is).unwrap_or_else(|| {
            groups.push(ResponseGroup {
                status: Some(StatusExpect::Single(status)),
                body: Vec::new(),
                count: 1,
                save: BTreeMap::new(),
            });
            groups.len() - 1
        });
        Ok(Value::Answer(From { step, group }))
    }

    // ---- What is expected ----

    fn matcher(
        &mut self,
        here: At,
        claim: Value<'b, 'a>,
        name: &str,
        args: Args<'b, 'a>,
        env: &Env<'b, 'a>,
    ) -> Read<Value<'b, 'a>> {
        let args = self.values(args, env)?;
        let (of, proof, not) = match claim {
            Value::Claim { of, proof, not } => (*of, proof, not),
            // Without an `expect`, it prepares.
            until => (until, false, false),
        };
        let (of, until) = match of {
            Value::Until(ask, within) => {
                // Said of a step that is not in the test yet: only then its place is known.
                let step_name = self.step_name();
                let step = match ask {
                    Ask::Http(r) => http(step_name, *r),
                    Ask::Sql { text, .. } if !writes(&text) => sql(step_name, text),
                    Ask::Redis(keys) => redis(step_name, keys),
                    Ask::Log(service) => log(step_name, service),
                    _ => return refuse(here, "`until` only asks: it does not change anything"),
                };
                let from = self.push(here, step)?;
                (self.seen(from), Some((from, within)))
            }
            of => (of, None),
        };
        let name = match (not, name) {
            (false, name) => name,
            (true, "toContain") => "not.toContain",
            (true, _) => return refuse(here, "after `not` goes only `toContain`"),
        };
        self.claim(here, &of, proof, name, args)?;
        let Some((from, timeout_s)) = until else {
            return Ok(of);
        };
        let made = self.steps.pop().expect("it was just pushed");
        debug_assert_eq!(from.step, self.steps.len());
        let mut step = made.step;
        let role = match proof {
            true => Role::Proof,
            false => Role::Setup,
        };
        set_role(&mut step, role);
        let step = WaitUntilStep {
            name: step.name().to_string(),
            role,
            timeout_s,
            interval_s: 1,
            step: Box::new(step),
            observe: None,
        };
        let ask = Ask::Until(Box::new(Step::WaitUntil(step)));
        Ok(self.ask(here, ask))
    }

    fn claim(
        &mut self,
        here: At,
        of: &Value<'b, 'a>,
        proof: bool,
        name: &str,
        args: Vec<Value<'b, 'a>>,
    ) -> Read<()> {
        let from = match of {
            Value::Answer(from) => *from,
            Value::Answers(step) => From {
                step: *step,
                group: 0,
            },
            Value::Found(f) => f.from,
            _ => unreachable!("`expect` takes only these"),
        };
        match (of, name) {
            (Value::Answer(_), "toAnswer") => {
                let mut args = args.into_iter();
                let status = args.next().and_then(|v| match v {
                    Value::Data(v) => status_of(&v),
                    _ => None,
                });
                let Some(status) = status else {
                    return refuse(here, "write `toAnswer(409, { code: 'IN_USE' })`");
                };
                self.status(here, from, StatusExpect::Single(status))?;
                if let Some(v) = args.next() {
                    let Json::Object(fields) = self.json(here, v)? else {
                        return refuse(here, "after the status go fields: `{ code: 'IN_USE' }`");
                    };
                    if fields.is_empty() {
                        return refuse(here, "`{}` says nothing of the body: leave it out");
                    }
                    let mut all = Vec::new();
                    flatten(here, "", fields, &mut all)?;
                    for condition in all {
                        self.condition(here, from, Part::Body, condition)?;
                    }
                }
                if args.next().is_some() {
                    return refuse(here, "write `toAnswer(409, { code: 'IN_USE' })`");
                }
            }
            (Value::Answers(step), "toAnswer") => {
                let how = "write one status for each request, in any order: `toAnswer([201, 409])`";
                let Ok([Value::Data(Json::Array(all))]) = <[Value; 1]>::try_from(args) else {
                    return refuse(here, how);
                };
                let mut counts = BTreeMap::new();
                for s in &all {
                    let Some(s) = status_of(s) else {
                        return refuse(here, how);
                    };
                    *counts.entry(s).or_insert(0) += 1;
                }
                let made = &mut self.steps[*step];
                let Step::HttpConcurrent(s) = &mut made.step else {
                    unreachable!("only a `together` has answers")
                };
                if all.len() != s.requests.len() {
                    let n = s.requests.len();
                    return refuse(here, format!("{n} requests went, so there are {n} answers"));
                }
                if !made.said.insert(usize::MAX) {
                    return refuse(here, "this was already said");
                }
                let one_of = counts.keys().copied().collect();
                s.expect.status = StatusExpect::OneOf(StatusOneOf { one_of });
                s.expect.counts = counts;
            }
            (Value::Answer(_) | Value::Answers(_), _) => {
                return refuse(
                    here,
                    "of an answer say `toAnswer(200)`, or say it of `answer.body`",
                );
            }
            (Value::Found(f), _) if f.part == Part::Status => {
                let status = match (name, args.as_slice()) {
                    ("toBe", [Value::Data(v)]) => status_of(v).map(StatusExpect::Single),
                    ("toBeOneOf", [Value::Data(Json::Array(all))]) => {
                        let all: Option<Vec<u16>> = all.iter().map(status_of).collect();
                        all.map(|one_of| StatusExpect::OneOf(StatusOneOf { one_of }))
                    }
                    _ => None,
                };
                let Some(status) = status else {
                    return refuse(here, "a status is `toBe(201)` or `toBeOneOf([200, 201])`");
                };
                self.status(here, from, status)?;
            }
            (Value::Found(f), _) if f.part == Part::Log => self.log(here, from, name, args)?,
            (Value::Found(f), "toStartWith" | "toBeGreaterThanOrEqual")
                if f.part == Part::Size
                    || (f.part == Part::Body && f.path.is_empty()) && name == "toStartWith" =>
            {
                self.not_of_until(here, from)?;
                let Step::Http(s) = step_in(&mut self.steps[from.step].step) else {
                    return refuse(here, "this is said of the answer of one request");
                };
                let raw = s.expect.raw.get_or_insert(RawExpect {
                    min_bytes: None,
                    starts_with: None,
                    integrity: None,
                });
                let twice = match (name, args.as_slice()) {
                    ("toStartWith", [Value::Data(Json::String(text))]) if f.part == Part::Body => {
                        fixed(here, text)?;
                        raw.starts_with.replace(text.clone()).is_some()
                    }
                    ("toBeGreaterThanOrEqual", [Value::Data(n)]) if n.is_u64() => {
                        std::mem::replace(&mut raw.min_bytes, n.as_u64()).is_some()
                    }
                    _ => return refuse(here, SIZE),
                };
                if twice {
                    return refuse(here, "this was already said");
                }
                // The bytes of a JSON have a beginning too, and it is not a text.
                if let [Value::Data(text @ Json::String(_))] = args.as_slice() {
                    let is_text = Condition {
                        includes: Some(Includes {
                            item: text.clone(),
                            times: None,
                            not: false,
                            in_json: false,
                        }),
                        ..Condition::default()
                    };
                    self.condition(here, from, Part::Body, is_text)?;
                }
            }
            (Value::Found(f), _) if f.part == Part::Size => return refuse(here, SIZE),
            (Value::Found(f), _) if f.piece.is_some() => {
                return refuse(
                    here,
                    "a piece of a text is for a later call: here say `toContain` of the whole",
                );
            }
            (Value::Found(f), _) => {
                // What came first cannot wait for what comes later, and `a === b` is `b === a`.
                let (mut f, mut args) = (f.clone(), args);
                if let (("toBe", [Value::Found(other)]), Part::Body) =
                    ((name, args.as_mut_slice()), f.part)
                    && other.from > f.from
                    && other.part == Part::Body
                    && other.piece.is_none()
                {
                    std::mem::swap(&mut f, other);
                }
                let condition = self.compared(here, &f, name, args)?;
                self.condition(here, f.from, f.part, condition)?;
                return self.used(here, f.from, proof);
            }
            _ => unreachable!("`expect` takes only these"),
        }
        self.used(here, from, proof)
    }

    fn used(&mut self, here: At, from: From, proof: bool) -> Read<()> {
        let made = &mut self.steps[from.step];
        made.proof |= proof;
        made.given |= !proof;
        if made.proof && made.given {
            return refuse(
                here,
                "the same answer has `given` and `expect`: it either prepares or proves",
            );
        }
        Ok(())
    }

    fn status(&mut self, here: At, from: From, status: StatusExpect) -> Read<()> {
        let made = &mut self.steps[from.step];
        if !made.said.insert(from.group) {
            return refuse(here, "the status of this answer was already said");
        }
        match step_in(&mut made.step) {
            Step::Http(s) => {
                s.expect.status = status;
                Ok(())
            }
            _ => refuse(here, "this answer was found by its status, which is known"),
        }
    }

    /// `expect(await log('api')).not.toContain('secret')`
    fn log(&mut self, here: At, from: From, name: &str, args: Vec<Value<'b, 'a>>) -> Read<()> {
        let how = "of a log say `toContain('...')` or `not.toContain('...')`";
        let Ok([text]) = <[Value; 1]>::try_from(args) else {
            return refuse(here, how);
        };
        let text = self.text(here, text)?;
        self.not_late(here, from, &text)?;
        self.not_of_until(here, from)?;
        let Step::Log(s) = step_in(&mut self.steps[from.step].step) else {
            unreachable!("only a `log` gives this")
        };
        if s.contains.is_some() || s.not_contains.is_some() {
            return refuse(
                here,
                "one look at a log says one thing: write `log(...)` again",
            );
        }
        match name {
            _ if text.is_empty() => return refuse(here, "every log has an empty text"),
            "toContain" => s.contains = Some(text),
            "not.toContain" => s.not_contains = Some(text),
            _ => return refuse(here, how),
        }
        Ok(())
    }

    /// Refuses a value of this step, or of a later one, which is not known when it is looked at.
    fn not_late(&self, here: At, from: From, says: &str) -> Read<()> {
        let late =
            |(says_it, (of, _)): (&String, &(From, _))| *of >= from && says.contains(says_it);
        match self.places.iter().any(late) {
            true => refuse(
                here,
                "this is compared with something of the same answer, or that comes after it",
            ),
            false => Ok(()),
        }
    }

    fn compared(
        &mut self,
        here: At,
        f: &Found,
        name: &str,
        args: Vec<Value<'b, 'a>>,
    ) -> Read<Condition> {
        let mut c = Condition {
            path: f.path.clone(),
            ..Condition::default()
        };
        let found = matches!(args.as_slice(), [Value::Found(_)]);
        let mut all = Vec::new();
        for v in args {
            all.push(self.json(here, v)?);
        }
        let mut includes = |item: &mut Json, times, not| {
            if *item == "" {
                return refuse(here, "every text contains an empty one");
            }
            c.includes = Some(Includes {
                item: item.take(),
                times,
                not,
                in_json: f.part == Part::Json,
            });
            Ok(())
        };
        match (name, all.as_mut_slice()) {
            ("toContain", [item]) => includes(item, None, false)?,
            ("not.toContain", [item]) => includes(item, None, true)?,
            ("toContain", [item, o]) if only(o, &["times"]) && o["times"].is_u64() => {
                let times = o["times"].as_u64().unwrap_or_default() as usize;
                if times == 0 {
                    return refuse(here, "what is not there is `not.toContain(...)`");
                }
                includes(item, Some(times), false)?;
            }
            _ if f.part == Part::Json => return refuse(here, STRINGIFY),
            _ => {}
        }
        if c.includes.is_some() {
            return Ok(c);
        }
        let is_whole = |v: &Json| v.is_array() || v.is_object();
        match (name, all.as_mut_slice()) {
            ("toBe", [v]) if !is_whole(v) => c.same = Some(vec![v.take()]),
            ("toBe", [_]) => return refuse(here, "a list or an object is compared with `toEqual`"),
            // A `{{=name}}` is known only when the test runs, and may be a list.
            ("toEqual", [v]) if is_whole(v) || found => c.same = Some(vec![v.take()]),
            ("toEqual", [_]) => return refuse(here, "one value is compared with `toBe`"),
            ("toBeOneOf", [Json::Array(all)]) if !all.is_empty() => {
                c.same = Some(std::mem::take(all));
            }
            ("toHaveLength", [n]) if n.is_u64() => c.length = n.as_u64().map(|n| n as usize),
            ("toBeGreaterThan", [Json::Number(n)]) => c.gt = Some(n.clone()),
            ("toBeGreaterThanOrEqual", [Json::Number(n)]) => c.gte = Some(n.clone()),
            ("toBeLessThan", [Json::Number(n)]) => c.lt = Some(n.clone()),
            ("toBeLessThanOrEqual", [Json::Number(n)]) => c.lte = Some(n.clone()),
            ("toBeDefined", []) => c.exists = Some(true),
            ("toBeUndefined", []) if f.part == Part::Headers => c.exists = Some(false),
            // Of what is not there, or is `null`, JavaScript does not say `undefined`: it throws.
            ("toBeUndefined", []) if !f.path.is_empty() => c.undefined = Some(true),
            _ => {
                return refuse(
                    here,
                    "say `toBe`, `toEqual`, `toBeOneOf`, `toContain`, `toHaveLength`, \
                     `toBeDefined`, `toBeUndefined`, or `toBeGreaterThan`, `toBeLessThan` and their \
                     `OrEqual` with a number of this file",
                );
            }
        }
        Ok(c)
    }

    /// What is said later of an `until` would be waited for too.
    fn not_of_until(&self, here: At, from: From) -> Read<()> {
        match &self.steps[from.step].step {
            Step::WaitUntil(_) => refuse(
                here,
                "say it in the `until`, which waits for it: `until(() => ...).toAnswer(200, { \
                 status: 'PAID' })`. To look once more, ask again",
            ),
            _ => Ok(()),
        }
    }

    fn condition(&mut self, here: At, from: From, part: Part, c: Condition) -> Read<()> {
        self.not_of_until(here, from)?;
        self.not_late(here, from, &serde_json::to_string(&c).unwrap_or_default())?;
        let conditions = match (step_in(&mut self.steps[from.step].step), part) {
            (Step::Http(s), Part::Headers) => &mut s.expect.headers,
            (Step::Http(s), _) => &mut s.expect.body,
            (Step::Sql(s), _) => &mut s.expect,
            (Step::Redis(s), _) => &mut s.expect,
            (Step::HttpConcurrent(s), Part::Body | Part::Json) => {
                &mut s.expect.responses[from.group].body
            }
            _ => return refuse(here, "this cannot be looked at"),
        };
        conditions.push(c);
        Ok(())
    }
}

fn step_in(step: &mut Step) -> &mut Step {
    match step {
        Step::WaitUntil(w) => &mut w.step,
        step => step,
    }
}

fn step_ref(step: &Step) -> &Step {
    match step {
        Step::WaitUntil(w) => &w.step,
        step => step,
    }
}

/// A call that nothing says how is answered has to work.
fn success() -> StatusExpect {
    StatusExpect::OneOf(StatusOneOf {
        one_of: (200..300).collect(),
    })
}

fn http(name: String, r: HttpRequest) -> Step {
    Step::Http(HttpStep {
        name,
        role: Role::Setup,
        service: r.service,
        provider: r.provider,
        method: r.method,
        path: r.path,
        persona: r.persona,
        headers: r.headers,
        body: r.body,
        body_text: r.body_text,
        multipart: r.multipart,
        basic: r.basic,
        expect: HttpExpect {
            status: success(),
            headers: Vec::new(),
            raw: None,
            body: Vec::new(),
        },
        save: BTreeMap::new(),
        observe: None,
    })
}

fn sql(name: String, query: String) -> Step {
    Step::Sql(SqlStep {
        name,
        role: Role::Setup,
        query,
        expect: Vec::new(),
        save: BTreeMap::new(),
        observe: None,
    })
}

fn redis(name: String, keys: Keys) -> Step {
    let mut step = RedisStep {
        name,
        role: Role::Setup,
        key: None,
        keys: None,
        queue: None,
        filter: Vec::new(),
        expect: Vec::new(),
        save: BTreeMap::new(),
        observe: None,
    };
    match keys {
        Keys::One(key) => step.key = Some(key),
        Keys::Like(pattern) => step.keys = Some(pattern),
        Keys::Queue(queue, filter) => (step.queue, step.filter) = (Some(queue), filter),
    }
    Step::Redis(step)
}

fn log(name: String, service: String) -> Step {
    Step::Log(LogStep {
        name,
        role: Role::Setup,
        service,
        contains: None,
        not_contains: None,
        observe: None,
    })
}

fn no_part() -> MultipartPart {
    MultipartPart {
        field: String::new(),
        value: None,
        content: None,
        content_base64: None,
        file: None,
        filename: None,
        content_type: None,
    }
}

/// `text.match(/id=(.+)/)`
fn pattern<'b, 'a>(here: At, f: Found, args: Args<'b, 'a>) -> Read<Value<'b, 'a>> {
    let how = "write a pattern with one group, and take it: `text.match(/token=(.+)/)[1]`";
    let [ts::Argument::RegExpLiteral(r)] = args else {
        return refuse(here, how);
    };
    if !r.regex.flags.is_empty() {
        return refuse(here, "a pattern has no flags here");
    }
    let regex = r.regex.pattern.text.to_string();
    match Regex::new(&regex) {
        Ok(is) if is.captures_len() == 2 && regex.len() <= MAX_REGEX_LEN => {}
        Ok(_) => return refuse(here, how),
        Err(e) => return refuse(here, format!("this pattern is not supported: {e}")),
    }
    if f.part != Part::Body || f.piece.is_some() {
        return refuse(here, "a pattern looks at a text of the body of an answer");
    }
    Ok(Value::Matched(Found {
        piece: Some(regex),
        ..f
    }))
}

/// Whether what comes after is nothing, or the options.
fn one_object(more: &[Value]) -> bool {
    matches!(more, [] | [Value::Data(Json::Object(_))])
}

/// Whether it is an object with these fields and no other.
fn only(v: &Json, fields: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|o| o.keys().all(|k| fields.contains(&k.as_str())))
}

fn status_of(v: &Json) -> Option<u16> {
    let status = u16::try_from(v.as_u64()?).ok()?;
    (100..600).contains(&status).then_some(status)
}

fn set_role(step: &mut Step, role: Role) {
    match step {
        Step::Http(s) => s.role = role,
        Step::HttpConcurrent(s) => s.role = role,
        Step::Sql(s) => s.role = role,
        Step::Redis(s) => s.role = role,
        Step::Log(s) => s.role = role,
        _ => {}
    }
}

/// Whether the statement changes something. A `WITH` does when it has a word that does.
fn writes(sql: &str) -> bool {
    let mut words = (sql.split(|c: char| !c.is_ascii_alphabetic()))
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_uppercase);
    let changes = |w: &str| ["INSERT", "UPDATE", "DELETE", "MERGE"].contains(&w);
    match words.next().as_deref() {
        Some("SELECT" | "VALUES" | "TABLE" | "SHOW") => false,
        Some("WITH") => words.any(|w| changes(&w)),
        _ => true,
    }
}

/// The step, once everything was said of it.
fn finish(made: Made) -> Read<Step> {
    let mut step = made.step;
    if made.proof {
        set_role(&mut step, Role::Proof);
    }
    match &mut step {
        Step::Sql(s) if s.expect.is_empty() && s.save.is_empty() => {
            return refuse(made.at, "nothing looks at what this `sql` reads");
        }
        Step::Redis(s) if s.expect.is_empty() && s.save.is_empty() => {
            return refuse(made.at, "nothing looks at what this reads of Redis");
        }
        Step::Log(s) if s.contains.is_none() && s.not_contains.is_none() => {
            return refuse(made.at, "nothing looks at this `log`");
        }
        Step::HttpConcurrent(s) => {
            for g in &mut s.expect.responses {
                let Some(StatusExpect::Single(status)) = g.status else {
                    unreachable!("`find` takes one by its status")
                };
                match s.expect.counts.get(&status) {
                    Some(1) => {}
                    Some(_) => {
                        return refuse(
                            made.at,
                            format!(
                                "more than one answer is {status}, so `find` does not say which"
                            ),
                        );
                    }
                    None => {
                        return refuse(
                            made.at,
                            format!("say which answers there are: `toAnswer([{status}, ...])`"),
                        );
                    }
                }
                for save in g.save.values() {
                    let path = match save {
                        SaveSpec::Whole(WholeSave { whole: path, .. }) => path,
                        SaveSpec::Path(_) | SaveSpec::Extract(_) | SaveSpec::Integrity(_) => {
                            unreachable!("only a YAML has these")
                        }
                    };
                    if !g.body.iter().any(|c| c.path == *path) {
                        g.body.push(Condition {
                            path: path.clone(),
                            exists: Some(true),
                            ..Condition::default()
                        });
                    }
                }
            }
            s.expect.responses.retain(|g| !g.body.is_empty());
        }
        _ => {}
    }
    Ok(step)
}

/// `{ data: { id: 1 }, tags: ['a'] }` as `data.id` and `tags`.
fn flatten(
    here: At,
    above: &str,
    fields: serde_json::Map<String, Json>,
    out: &mut Vec<Condition>,
) -> Read<()> {
    for (name, v) in fields {
        named(here, &name)?;
        let path = match above {
            "" => name,
            above => format!("{above}.{name}"),
        };
        match v {
            Json::Object(more) if !more.is_empty() => flatten(here, &path, more, out)?,
            v => out.push(Condition {
                path,
                same: Some(vec![v]),
                ..Condition::default()
            }),
        }
    }
    Ok(())
}

/// The status in `(r) => r.status === 201`.
fn found_status(f: &ts::ArrowFunctionExpression) -> Option<u16> {
    let ([p], ts::ArrowFunctionBody::BinaryExpression(b)) = (f.params.items.as_slice(), &f.body)
    else {
        return None;
    };
    let ts::BindingPattern::BindingIdentifier(name) = &p.pattern else {
        return None;
    };
    let (ts::Expression::StaticMemberExpression(m), ts::Expression::NumericLiteral(n)) =
        (&b.left, &b.right)
    else {
        return None;
    };
    let of = matches!(&m.object, ts::Expression::Identifier(i) if i.name == name.name);
    let is = b.operator == ts::BinaryOperator::StrictEquality && m.property.name == "status";
    (of && is && n.value.fract() == 0.0 && (100.0..600.0).contains(&n.value))
        .then_some(n.value as u16)
}

/// A field that has a place in a path.
fn named(here: At, field: &str) -> Read<()> {
    match field {
        "" => refuse(here, "a field without a name cannot be read"),
        f if f.contains('.') => refuse(here, "a field with `.` in its name cannot be read"),
        f => fixed(here, f),
    }
}

/// A text that nothing of an answer is in.
fn fixed(here: At, text: &str) -> Read<()> {
    match text.contains("{{") {
        true => refuse(
            here,
            "this is a text of this file, and not something that an answer gave",
        ),
        false => Ok(()),
    }
}

fn key(k: &ts::PropertyKey) -> Option<String> {
    match k {
        ts::PropertyKey::StaticIdentifier(i) => Some(i.name.to_string()),
        ts::PropertyKey::StaticStringLiteral(s) => s.value.as_str().map(str::to_string),
        _ => None,
    }
}

fn number(n: f64) -> Json {
    match n.fract() == 0.0 && n.abs() <= MAX_WHOLE {
        true => json!(n as i64),
        false => json!(n),
    }
}

/// A text of the file, where `{{` would be taken for a value of another step.
fn own_text(here: At, text: Option<&str>) -> Read<&str> {
    let Some(text) = text else {
        return refuse(here, "this text has a broken escape");
    };
    match text.contains("{{") {
        true => refuse(here, TWO_BRACES),
        false => Ok(text),
    }
}

/// `'90s'` or `'5m'`
fn seconds(time: &str) -> Option<u64> {
    let (n, unit) = match (time.strip_suffix('s'), time.strip_suffix('m')) {
        (Some(n), _) => (n, 1),
        (_, Some(n)) => (n, 60),
        _ => return None,
    };
    n.parse::<u64>().ok()?.checked_mul(unit)
}

#[cfg(test)]
#[path = "api_test_tests.rs"]
mod tests;
