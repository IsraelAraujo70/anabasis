//! [`Prisma`]: the Prisma client behind [`DataAccess`].

use std::rc::Rc;

use oxc_ast::ast::{CallExpression, Expression};
use oxc_span::Span;

use super::calls::{CLIENT_DB_METHODS, MODEL_METHODS, WRITE_METHODS};
use super::schema::Schema;
use crate::adapter::{CallShape, DataAccess};
use crate::extract::Extractor;
use crate::extract::interp::{lower_first, prop_name, strip_parens};
use crate::extract::value::{Handle, Obj, Sql, Value};

/// The Prisma client (`prisma-client` and `prisma-client-js` generators).
#[derive(Debug)]
pub struct Prisma;

pub static PRISMA: Prisma = Prisma;

impl DataAccess for Prisma {
    fn is_client_class(&self, name: &str) -> bool {
        name == "PrismaClient"
    }

    /// Prisma enums, and the `Prisma` / `$Enums` namespaces of the
    /// generated client.
    fn package_import<'a>(&self, schema: &Schema, name: &str) -> Value<'a> {
        if schema.enum_def(name).is_some() {
            return Value::Enum(name.to_owned());
        }
        let enums = || Obj {
            props: schema
                .enums
                .iter()
                .map(|e| (e.name.clone(), Value::Enum(e.name.clone())))
                .collect(),
            opaque: true,
            absent: Vec::new(),
        };
        match name {
            "$Enums" => Value::Object(Rc::new(enums())),
            "Prisma" => Value::Namespace,
            _ => Value::Unknown,
        }
    }

    fn model_accessor(&self, schema: &Schema, key: &str) -> Option<usize> {
        schema
            .models
            .iter()
            .position(|m| lower_first(&m.name) == key)
    }

    fn namespace_member<'a>(&self, schema: &Schema, key: &str) -> Value<'a> {
        match key {
            // The Decimal.js class Prisma re-exports.
            "Decimal" => Value::DecimalCtor,
            "TransactionIsolationLevel" => Value::Object(Rc::new(Obj {
                props: super::ISOLATION_LEVELS
                    .iter()
                    .map(|l| ((*l).to_owned(), Value::Str((*l).to_owned())))
                    .collect(),
                opaque: false,
                absent: Vec::new(),
            })),
            "empty" => Value::Sql(Rc::new(Sql {
                text: String::new(),
                params: Vec::new(),
                dynamic: true,
            })),
            name if schema.enum_def(name).is_some() => Value::Enum(name.to_owned()),
            _ => Value::Unknown,
        }
    }

    fn namespace_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        method: &str,
    ) -> Option<Value<'a>> {
        if method == "Decimal" {
            return Some(ex.decimal_of(&call.arguments));
        }
        if !matches!(method, "raw" | "join" | "sql") {
            return None;
        }
        ex.eval_args(&call.arguments);
        Some(Value::Sql(Rc::new(Sql {
            text: String::new(),
            params: Vec::new(),
            dynamic: true,
        })))
    }

    fn client_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        handle: Handle,
        method: &str,
    ) -> Value<'a> {
        ex.client_call(call, handle, method)
    }

    fn model_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        handle: Handle,
        model: usize,
        method: &str,
    ) -> Value<'a> {
        ex.prisma_call(call, handle, model, method)
    }

    fn dynamic_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        model: Option<usize>,
    ) -> Value<'a> {
        ex.dynamic_prisma_call(call, model)
    }

    fn lost_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        object: &'a Expression<'a>,
        method: &str,
    ) -> Option<Value<'a>> {
        ex.lost_prisma_call(call, object, method)
    }

    fn tagged<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        tag: &'a Expression<'a>,
        span: Span,
        text: String,
        params: Vec<Value<'a>>,
        dynamic: bool,
    ) -> Option<Value<'a>> {
        ex.prisma_tagged(tag, span, text, params, dynamic)
    }

    /// `Prisma.raw(...)`, `Prisma.join(...)`, `Prisma.empty` or a nested
    /// `sql` template.
    fn is_fragment(&self, e: &Expression<'_>) -> bool {
        match strip_parens(e) {
            Expression::TaggedTemplateExpression(_) => true,
            Expression::CallExpression(c) => strip_parens(&c.callee)
                .as_member_expression()
                .and_then(prop_name)
                .is_some_and(|p| matches!(p, "raw" | "join" | "sql")),
            other => other.as_member_expression().and_then(prop_name) == Some("empty"),
        }
    }

    /// `<x>.<model>.<method>(...)` or `<x>.$transaction/$executeRaw...(...)`,
    /// whatever `<x>` is.
    fn call_shape(&self, schema: &Schema, call: &CallExpression<'_>) -> Option<CallShape> {
        let member = strip_parens(&call.callee).as_member_expression()?;
        let method = prop_name(member)?;
        if CLIENT_DB_METHODS.contains(&method) {
            return Some(if method == "$transaction" {
                CallShape::Transaction
            } else {
                CallShape::Raw
            });
        }
        if !MODEL_METHODS.contains(&method) {
            return None;
        }
        let accessor = prop_name(member.object().as_member_expression()?)?;
        let model = self.model_accessor(schema, accessor)?;
        Some(CallShape::Model {
            model,
            method: method.to_owned(),
            writes: WRITE_METHODS.contains(&method),
        })
    }

    /// `$`-methods and model accessors.
    fn client_member(&self, schema: &Schema, key: &str) -> bool {
        key.starts_with('$') || self.model_accessor(schema, key).is_some()
    }

    fn opens_transaction(&self, method: &str) -> bool {
        method == "$transaction"
    }

    fn is_raw_tag(&self, tag: &Expression<'_>) -> bool {
        strip_parens(tag)
            .as_member_expression()
            .and_then(prop_name)
            .is_some_and(|p| p == "$executeRaw" || p == "$queryRaw")
    }

    /// `autoincrement()` and `sequence()` are not: the next number can be
    /// guessed.
    fn generated_default(&self, default: &str) -> bool {
        ["uuid", "cuid", "nanoid", "ulid"]
            .iter()
            .any(|f| default.starts_with(&format!("{f}(")))
    }
}
