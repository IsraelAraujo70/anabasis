//! Generic entry points (`[entry_points] mode = "generic"`): no framework
//! adapter decides what an entry point is. Every exported function, and
//! every method of an exported class, whose reachable code touches the
//! database is one, with the `exported` trigger: it may run at any time,
//! any number of times at once, with any input. That over-approximates
//! (code that only an internal caller runs is a process of its own too),
//! so it never hides a bug; a declared scope (`[scope]`) narrows it.
//!
//! The framework adapter it wraps stays a precision layer: a method it
//! recognizes keeps its own trigger (a route, a topic, a schedule), and its
//! dependency injection still resolves what an instance holds. A project
//! with no framework at all just gets nothing from it.

use oxc_ast::ast::Argument;

use super::{Decorator, Framework, Injection, ModuleDecl, ModuleGraph, Providers, Token};
use crate::ir::Trigger;

pub struct Generic {
    precision: Box<dyn Framework>,
}

impl Generic {
    /// Generic entry points, with `precision` for what it recognizes.
    pub fn new(precision: Box<dyn Framework>) -> Generic {
        Generic { precision }
    }
}

impl Framework for Generic {
    fn trigger(&self, class: &[Decorator], name: &str, method: &[Decorator]) -> Option<Trigger> {
        self.precision.trigger(class, name, method)
    }

    fn exported_trigger(&self) -> Option<Trigger> {
        Some(Trigger::Exported)
    }

    fn lifecycle_hooks(&self) -> &'static [&'static str] {
        self.precision.lifecycle_hooks()
    }

    fn entry_points(&self) -> &'static str {
        "every exported function or method of an exported class that reaches the database, and what the framework adapter recognizes"
    }

    fn module<'a>(&self, class: &[Decorator<'a>]) -> Option<ModuleDecl<'a>> {
        self.precision.module(class)
    }

    fn injection_token<'a>(&self, decorators: &[Decorator<'a>]) -> Option<Injection<'a>> {
        self.precision.injection_token(decorators)
    }

    fn may_declare_module(&self, args: &[Argument<'_>]) -> bool {
        self.precision.may_declare_module(args)
    }

    fn is_metadata_decorator(&self, package: &str, name: &str) -> bool {
        self.precision.is_metadata_decorator(package, name)
    }

    fn writes_container_metadata(&self, package: &str, name: &str, key: Option<&str>) -> bool {
        self.precision.writes_container_metadata(package, name, key)
    }

    fn is_lazy_reference(&self, name: &str) -> bool {
        self.precision.is_lazy_reference(name)
    }

    fn providers<'a>(
        &self,
        graph: &ModuleGraph<'a>,
        token: &Token,
        into: Option<&Token>,
    ) -> Providers<'a> {
        self.precision.providers(graph, token, into)
    }
}
