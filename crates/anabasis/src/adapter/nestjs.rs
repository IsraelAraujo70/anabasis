//! The NestJS framework adapter: which methods are entry points, and what
//! starts each one.
//!
//! | NestJS | IR trigger |
//! |---|---|
//! | `@Controller(prefix)` + `@Get`/`@Post`/... `(path)` | `http`, `route`: `"POST /prefix/path"` |
//! | `@EventPattern`/`@MessagePattern(pattern)`, the app on `Transport.KAFKA` | `message`, `transport` `kafka`, `channel`: the topic |
//! | the same on another transport | `message` with no `transport`, `channel`: the pattern |
//! | `@Processor(queue)` (`@nestjs/bullmq`, `@nestjs/bull`) + its `process` method | `message`, `transport` `bullmq`, `channel`: the queue |
//! | `@Cron(expression)` | `cron`, `schedule`: the expression, or the `CronExpression` member |
//!
//! Lifecycle hooks and methods with other decorators (`@OnEvent`,
//! `@Interval`, ...) are not entry points: the extractor lists the database
//! work they reach as `uncovered`.

use oxc_ast::ast::{Argument, ArrayExpressionElement, Expression, ObjectPropertyKind};
use oxc_span::GetSpan;

use super::{Decorator, Framework};
use crate::ir::Trigger;

#[derive(Debug)]
pub struct NestJs {
    /// Some file sets up a Kafka microservice: message patterns are topics.
    kafka: bool,
}

impl NestJs {
    /// The adapter for a project whose sources are `texts`.
    pub fn new<'t>(mut texts: impl Iterator<Item = &'t str>) -> NestJs {
        NestJs {
            kafka: texts.any(|t| t.contains("Transport.KAFKA")),
        }
    }
}

const HTTP_METHODS: [(&str, &str); 8] = [
    ("Get", "GET"),
    ("Post", "POST"),
    ("Put", "PUT"),
    ("Patch", "PATCH"),
    ("Delete", "DELETE"),
    ("Options", "OPTIONS"),
    ("Head", "HEAD"),
    ("All", "ALL"),
];

const LIFECYCLE: [&str; 5] = [
    "onModuleInit",
    "onApplicationBootstrap",
    "onModuleDestroy",
    "beforeApplicationShutdown",
    "onApplicationShutdown",
];

/// The arguments of the decorator imported as `name` from one of `packages`.
fn find<'d, 'a>(
    decorators: &'d [Decorator<'a>],
    packages: &[&str],
    name: &str,
) -> Option<&'d Decorator<'a>> {
    decorators
        .iter()
        .find(|d| packages.contains(&d.package.as_str()) && d.name == name)
}

impl Framework for NestJs {
    fn trigger(&self, class: &[Decorator], name: &str, method: &[Decorator]) -> Option<Trigger> {
        let controller =
            find(class, &["@nestjs/common"], "Controller").map(|d| route_prefix(d.args));
        for dec in method {
            match (dec.package.as_str(), dec.name.as_str()) {
                ("@nestjs/common", http) if controller.is_some() => {
                    if let Some((_, verb)) = HTTP_METHODS.iter().find(|(d, _)| *d == http) {
                        let path = first_string(dec.args).unwrap_or_default();
                        let route = join_route(controller.as_deref().unwrap_or_default(), &path);
                        return Some(Trigger::Http {
                            route: format!("{verb} {route}"),
                        });
                    }
                }
                ("@nestjs/microservices", "EventPattern" | "MessagePattern") => {
                    let pattern = first_string(dec.args).unwrap_or_else(|| {
                        dec.args
                            .first()
                            .map(|a| span_text(dec.source, a.span()).to_owned())
                            .unwrap_or_default()
                    });
                    return Some(Trigger::Message {
                        transport: self.kafka.then(|| "kafka".to_owned()),
                        channel: pattern,
                    });
                }
                ("@nestjs/schedule", "Cron") => {
                    let schedule = match dec.args.first() {
                        Some(Argument::StringLiteral(s)) => {
                            s.value.as_str().unwrap_or_default().to_owned()
                        }
                        Some(Argument::StaticMemberExpression(m)) => {
                            m.property.name.as_str().to_owned()
                        }
                        Some(other) => span_text(dec.source, other.span()).to_owned(),
                        None => String::new(),
                    };
                    return Some(Trigger::Cron { schedule });
                }
                _ => {}
            }
        }
        // A queue named by something other than a literal (a constant) is
        // reported by its text, as a pattern is.
        let processor =
            find(class, &["@nestjs/bullmq", "@nestjs/bull"], "Processor").map(|d| {
                first_string(d.args).unwrap_or_else(|| {
                    d.args
                        .first()
                        .map(|a| span_text(d.source, a.span()).to_owned())
                        .unwrap_or_default()
                })
            });
        match processor {
            Some(queue) if name == "process" => Some(Trigger::Message {
                transport: Some("bullmq".to_owned()),
                channel: queue,
            }),
            _ => None,
        }
    }

    fn lifecycle_hooks(&self) -> &'static [&'static str] {
        &LIFECYCLE
    }

    fn entry_points(&self) -> &'static str {
        "controller route, Kafka or BullMQ handler, cron"
    }
}

fn span_text(source: &str, span: oxc_span::Span) -> &str {
    &source[span.start as usize..(span.end as usize).min(source.len())]
}

fn route_prefix(args: &[Argument<'_>]) -> String {
    if let Some(path) = first_string(args) {
        return path;
    }
    if let Some(Argument::ObjectExpression(obj)) = args.first() {
        for prop in &obj.properties {
            if let ObjectPropertyKind::ObjectProperty(prop) = prop
                && prop.key.is_specific_static_name("path")
                && let Expression::StringLiteral(s) = &prop.value
            {
                return s.value.as_str().unwrap_or_default().to_owned();
            }
        }
    }
    String::new()
}

fn first_string(args: &[Argument<'_>]) -> Option<String> {
    match args.first()? {
        Argument::StringLiteral(s) => s.value.as_str().map(str::to_owned),
        Argument::ArrayExpression(a) => match a.elements.first()? {
            ArrayExpressionElement::StringLiteral(s) => s.value.as_str().map(str::to_owned),
            _ => None,
        },
        Argument::ObjectExpression(obj) => obj.properties.iter().find_map(|prop| {
            let ObjectPropertyKind::ObjectProperty(prop) = prop else {
                return None;
            };
            if !prop.key.is_specific_static_name("name") {
                return None;
            }
            match &prop.value {
                Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                _ => None,
            }
        }),
        _ => None,
    }
}

fn join_route(prefix: &str, path: &str) -> String {
    let parts: Vec<&str> = [prefix, path]
        .iter()
        .flat_map(|p| p.split('/'))
        .filter(|s| !s.is_empty())
        .collect();
    format!("/{}", parts.join("/"))
}
