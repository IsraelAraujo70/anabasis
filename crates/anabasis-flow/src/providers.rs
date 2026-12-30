//! Reads `providers/<name>.ts`: what stands for a provider in a test. It is data,
//! routes and answers, and nothing in it is run. `check` serves nothing: it only
//! says whether the file can be used. `run` serves it (`anabasis_core::stand_in`).

use std::collections::{BTreeSet, HashMap};

use oxc_allocator::Allocator;
use oxc_ast::ast as ts;
use oxc_span::GetSpan;

use serde_json::Value as Json;

use super::ast::{Read, refuse};
use super::syntax::{at, parse, plain};
use anabasis_core::stand_in::{Answers, Reply, Route};

const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE"];
const DATA: &str =
    "a provider only has fixed data: texts, numbers, lists, objects and `reply(...)`";

/// What is in the file.
#[derive(Debug, Clone, Default)]
pub struct File {
    /// The variable of the service with the address.
    pub env_var: String,
    pub routes: Vec<Route>,
}

impl File {
    /// The answers that some route gives.
    pub fn answers(&self) -> BTreeSet<&str> {
        let named = self.routes.iter().flat_map(|r| match &r.answers {
            Answers::OneOf(all) => all.as_slice(),
            Answers::Always(_) => &[],
        });
        named.map(|(word, _)| word.as_str()).collect()
    }

    /// Whether it counts this: `calls`, an answer, or a route.
    pub fn counts(&self, what: &str) -> bool {
        let is_route = |r: &Route| what == format!("{} {}", r.method, r.path);
        what == "calls" || self.answers().contains(what) || self.routes.iter().any(is_route)
    }
}

#[derive(Clone)]
enum Data {
    Reply(Reply),
    Object(Vec<(String, Data)>),
    Value(Json),
}

const REPLY_INSIDE: &str = "a `reply(...)` is an answer of a route, and does not go inside another";

impl Data {
    fn has_reply(&self) -> bool {
        match self {
            Data::Reply(_) => true,
            Data::Object(all) => all.iter().any(|(_, d)| d.has_reply()),
            Data::Value(_) => false,
        }
    }

    /// The value, which has no reply inside.
    fn json(self) -> Json {
        match self {
            Data::Value(v) => v,
            Data::Object(all) => {
                let all = all.into_iter().map(|(name, d)| (name, d.json()));
                Json::Object(all.collect())
            }
            Data::Reply(_) => Json::Null,
        }
    }
}

#[derive(Default)]
struct Reader {
    names: HashMap<String, Data>,
    imported: BTreeSet<String>,
    file: File,
}

pub fn read(text: &str) -> Read<File> {
    let allocator = Allocator::default();
    let program = parse(&allocator, text)?;
    let mut r = Reader::default();
    for s in &program.body {
        r.statement(s)?;
    }
    if r.file.env_var.is_empty() {
        return Err(super::ast::Refusal {
            at: None,
            message: "say which variable of the service has its address: `standsFor('BANK_URL')`"
                .into(),
        });
    }
    if r.file.routes.is_empty() {
        return Err(super::ast::Refusal {
            at: None,
            message: "it has no routes: `on('POST /charges', reply(201))`".into(),
        });
    }
    Ok(r.file)
}

impl Reader {
    fn statement(&mut self, s: &ts::Statement) -> Read<()> {
        match s {
            ts::Statement::EmptyStatement(_) => Ok(()),
            ts::Statement::ImportDeclaration(i) => {
                let empty = i.specifiers.as_ref().is_none_or(|s| s.is_empty());
                if empty || i.import_kind.is_type() {
                    let says =
                        "import the words: `import { on, reply, standsFor } from 'anabasis'`";
                    return refuse(at(i.span), says);
                }
                for s in i.specifiers.iter().flatten() {
                    let known = matches!(s, ts::ImportDeclarationSpecifier::ImportSpecifier(s)
                        if ["standsFor", "on", "reply"].contains(&s.local.name.as_str())
                            && !s.import_kind.is_type()
                            && s.imported.name() == s.local.name.as_str());
                    if !known {
                        let says = "the words of a provider are `standsFor`, `on` and `reply`";
                        return refuse(at(s.span()), says);
                    }
                    self.imported.insert(s.local().name.to_string());
                }
                match i.source.value == "anabasis" {
                    true => Ok(()),
                    false => refuse(at(i.span), "a provider only imports from 'anabasis'"),
                }
            }
            ts::Statement::VariableDeclaration(v)
                if v.kind == ts::VariableDeclarationKind::Const =>
            {
                for d in &v.declarations {
                    if let Some(t) = &d.type_annotation {
                        return refuse(at(t.span), "leave the type out: it comes from the value");
                    }
                    let (ts::BindingPattern::BindingIdentifier(name), Some(value)) =
                        (&d.id, &d.init)
                    else {
                        return refuse(at(d.span), "write one name and its value");
                    };
                    let data = self.data(value)?;
                    if self.imported.contains(name.name.as_str()) {
                        return refuse(at(d.span), "this name is already used");
                    }
                    if self.names.insert(name.name.to_string(), data).is_some() {
                        return refuse(at(d.span), "this name is already used");
                    }
                }
                Ok(())
            }
            ts::Statement::ExpressionStatement(e) => self.call(&e.expression),
            other => refuse(
                at(other.span()),
                "a provider has `const`, `standsFor` and `on`",
            ),
        }
    }

    /// A call to a word that the file imports.
    fn word<'b, 'a>(&self, e: &'b ts::Expression<'a>) -> Read<Option<Call<'b, 'a>>> {
        let call = called(e);
        if let Some((word, _)) = &call
            && ["standsFor", "on", "reply"].contains(word)
            && !self.imported.contains(*word)
        {
            let says = format!("import `{word}`: `import {{ {word} }} from 'anabasis'`");
            return refuse(at(e.span()), says);
        }
        Ok(call)
    }

    fn call(&mut self, e: &ts::Expression) -> Read<()> {
        let here = at(e.span());
        match self.word(e)? {
            Some(("standsFor", args)) => {
                let [name] = args.as_slice() else {
                    return refuse(here, "write `standsFor('BANK_URL')`");
                };
                if !self.file.env_var.is_empty() {
                    return refuse(here, "`standsFor` is here twice");
                }
                self.file.env_var = self.text(name)?;
                Ok(())
            }
            Some(("on", args)) => {
                let [route, what] = args.as_slice() else {
                    return refuse(here, "write `on('POST /charges', reply(201))`");
                };
                let route = self.text(route)?;
                let Some((method, path)) = (route.split_once(' '))
                    .filter(|(m, path)| METHODS.contains(m) && path.starts_with('/'))
                else {
                    return refuse(here, "write the route as 'POST /charges/{id}'");
                };
                let mut before = self.file.routes.iter();
                if before.any(|r| r.method == method && r.path == path) {
                    return refuse(here, "this route is here twice");
                }
                let answers = match self.data(what)? {
                    Data::Reply(reply) => Answers::Always(reply),
                    Data::Object(answers) if !answers.is_empty() => {
                        let mut all = Vec::new();
                        for (word, answer) in answers {
                            let Data::Reply(reply) = answer else {
                                let says = format!("'{word}' is not a `reply(...)`");
                                return refuse(at(what.span()), says);
                            };
                            all.push((word, reply));
                        }
                        Answers::OneOf(all)
                    }
                    _ => {
                        return refuse(
                            at(what.span()),
                            "give one `reply(...)`, or one for each answer: `{ paid: reply(201) }`",
                        );
                    }
                };
                self.file.routes.push(Route {
                    method: method.to_string(),
                    path: path.to_string(),
                    answers,
                });
                Ok(())
            }
            _ => refuse(here, "a provider has `const`, `standsFor` and `on`"),
        }
    }

    fn text(&self, e: &ts::Expression) -> Read<String> {
        match self.data(e)? {
            Data::Value(Json::String(t)) if !t.trim().is_empty() => Ok(t),
            _ => refuse(at(e.span()), "this is a text"),
        }
    }

    fn data(&self, e: &ts::Expression) -> Read<Data> {
        let here = at(e.span());
        match e {
            ts::Expression::ParenthesizedExpression(p) => self.data(&p.expression),
            ts::Expression::StringLiteral(s) => {
                Ok(Data::Value(plain(here, s.value.as_str())?.into()))
            }
            ts::Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
                let text = t.quasis.first().and_then(|q| q.value.cooked);
                Ok(Data::Value(
                    plain(here, text.and_then(|t| t.as_str()))?.into(),
                ))
            }
            ts::Expression::NumericLiteral(n) => Ok(Data::Value(number(n.value))),
            ts::Expression::UnaryExpression(u)
                if u.operator == ts::UnaryOperator::UnaryNegation
                    && matches!(u.argument, ts::Expression::NumericLiteral(_)) =>
            {
                let ts::Expression::NumericLiteral(n) = &u.argument else {
                    unreachable!("it is a number")
                };
                Ok(Data::Value(number(-n.value)))
            }
            ts::Expression::BooleanLiteral(b) => Ok(Data::Value(b.value.into())),
            ts::Expression::NullLiteral(_) => Ok(Data::Value(Json::Null)),
            ts::Expression::Identifier(i) => match self.names.get(i.name.as_str()) {
                Some(data) => Ok(data.clone()),
                None => refuse(
                    here,
                    format!("this file does not declare `{}` above", i.name),
                ),
            },
            ts::Expression::ArrayExpression(a) => {
                let mut all = Vec::new();
                for item in &a.elements {
                    match item.as_expression() {
                        Some(item) => all.push(self.inside(item)?.json()),
                        None => return refuse(at(item.span()), DATA),
                    }
                }
                Ok(Data::Value(Json::Array(all)))
            }
            ts::Expression::ObjectExpression(o) => self.object(o),
            _ => match self.word(e)? {
                Some(("reply", args)) => {
                    let (Some(status), true) = (args.first(), args.len() <= 2) else {
                        return refuse(here, "write `reply(201, { ... })`");
                    };
                    let number = match self.data(status)? {
                        Data::Value(n) => n.as_u64().and_then(|n| u16::try_from(n).ok()),
                        _ => None,
                    };
                    let Some(number) = number.filter(|n| (200..600).contains(n)) else {
                        return refuse(at(status.span()), "this is a status, from 200 to 599");
                    };
                    let body = match args.get(1) {
                        Some(body) => self.inside(body)?.json(),
                        None => Json::Null,
                    };
                    Ok(Data::Reply(Reply {
                        status: number,
                        body,
                    }))
                }
                _ => refuse(here, DATA),
            },
        }
    }

    /// A value inside another, which no `reply(...)` is.
    fn inside(&self, e: &ts::Expression) -> Read<Data> {
        let data = self.data(e)?;
        match data.has_reply() {
            true => refuse(at(e.span()), REPLY_INSIDE),
            false => Ok(data),
        }
    }

    fn object(&self, o: &ts::ObjectExpression) -> Read<Data> {
        let mut all: Vec<(String, Data)> = Vec::new();
        let mut own = BTreeSet::new();
        let put = |all: &mut Vec<(String, Data)>, name: String, data: Data| match all
            .iter_mut()
            .find(|(n, _)| *n == name)
        {
            Some((_, old)) => *old = data,
            None => all.push((name, data)),
        };
        for p in &o.properties {
            match p {
                ts::ObjectPropertyKind::ObjectProperty(p) => {
                    let name = match &p.key {
                        ts::PropertyKey::StaticIdentifier(i) => i.name.to_string(),
                        ts::PropertyKey::StaticStringLiteral(s) => {
                            plain(at(s.span), s.value.as_str())?
                        }
                        other => return refuse(at(other.span()), "write `name: value`"),
                    };
                    if !own.insert(name.clone()) {
                        return refuse(at(p.span), format!("'{name}' is here twice"));
                    }
                    put(&mut all, name, self.data(&p.value)?);
                }
                ts::ObjectPropertyKind::SpreadProperty(s) => match self.data(&s.argument)? {
                    Data::Object(more) => {
                        more.into_iter().for_each(|(n, d)| put(&mut all, n, d));
                    }
                    _ => return refuse(at(s.span), "`...` takes an object of this file"),
                },
                other => return refuse(at(other.span()), "write `name: value`"),
            }
        }
        Ok(Data::Object(all))
    }
}

fn number(n: f64) -> Json {
    match n.fract() == 0.0 && n.abs() < 9e15 {
        true => Json::from(n as i64),
        false => Json::from(n),
    }
}

type Call<'b, 'a> = (&'b str, Vec<&'b ts::Expression<'a>>);

/// A call to a word, with its arguments.
fn called<'b, 'a>(e: &'b ts::Expression<'a>) -> Option<Call<'b, 'a>> {
    let ts::Expression::CallExpression(c) = e else {
        return None;
    };
    let ts::Expression::Identifier(name) = &c.callee else {
        return None;
    };
    let args: Option<Vec<_>> = c.arguments.iter().map(|a| a.as_expression()).collect();
    (!c.optional && c.type_arguments.is_none()).then_some((name.name.as_str(), args?))
}
