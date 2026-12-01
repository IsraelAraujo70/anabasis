//! The declared scope (`[scope]` in `anabasis.toml`): which entry points a
//! check is about. A real backend has hundreds; a promise is often meant
//! for a few of them (a worker, a webhook) under the assumption that the
//! rest (an admin override, a data fix) is reviewed some other way.
//!
//! The IR keeps every process: the scope is an assumption of the check, not
//! a fact about the code. It is applied to the processes before slicing,
//! and each slice keeps the processes the scope left out that its model
//! would otherwise have kept, so the report names them (`docs/model.md`,
//! "Declared scope").

use std::fmt;

use serde::Deserialize;

use crate::ir::{Ir, Op, Process, Trigger};

/// `include` and `exclude`, each a list of patterns. An entry point is in
/// scope when some `include` pattern matches it (or `include` is empty)
/// and no `exclude` pattern does. Both empty: every entry point, the same
/// check as with no scope at all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    #[serde(default)]
    pub include: Vec<Pattern>,
    #[serde(default)]
    pub exclude: Vec<Pattern>,
}

/// One pattern, a table of one key. `*` in its text matches any run of
/// characters.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pattern {
    /// `{ class = "AdminController" }`: every method of the class.
    Class(String),
    /// `{ method = "OrdersController.ship" }`: the process id.
    Method(String),
    /// `{ route = "POST /webhooks/*" }`: a request's method and path, or
    /// its path alone when the pattern has no space (`"/admin/*"`).
    Route(String),
    /// `{ trigger = "cron" }`: every entry point of one kind.
    Trigger(TriggerKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    Http,
    Message,
    Cron,
}

impl fmt::Display for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Pattern::Class(p) => write!(f, "{{ class = \"{p}\" }}"),
            Pattern::Method(p) => write!(f, "{{ method = \"{p}\" }}"),
            Pattern::Route(p) => write!(f, "{{ route = \"{p}\" }}"),
            Pattern::Trigger(k) => write!(
                f,
                "{{ trigger = \"{}\" }}",
                match k {
                    TriggerKind::Http => "http",
                    TriggerKind::Message => "message",
                    TriggerKind::Cron => "cron",
                }
            ),
        }
    }
}

impl Pattern {
    fn matches(&self, p: &Process) -> bool {
        match self {
            Pattern::Class(pat) => {
                let class = p.id.rsplit_once('.').map_or(p.id.as_str(), |(c, _)| c);
                glob(pat, class)
            }
            Pattern::Method(pat) => glob(pat, &p.id),
            Pattern::Route(pat) => match &p.trigger {
                Trigger::Http { route } if pat.contains(' ') => glob(pat, route),
                Trigger::Http { route } => glob(
                    pat,
                    route
                        .split_once(' ')
                        .map_or(route.as_str(), |(_, path)| path),
                ),
                _ => false,
            },
            Pattern::Trigger(kind) => matches!(
                (kind, &p.trigger),
                (TriggerKind::Http, Trigger::Http { .. })
                    | (TriggerKind::Message, Trigger::Message { .. })
                    | (TriggerKind::Cron, Trigger::Cron { .. })
            ),
        }
    }
}

impl Scope {
    /// No pattern: every entry point is in scope.
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    /// Whether the check is about `p`.
    pub fn admits(&self, p: &Process) -> bool {
        (self.include.is_empty() || self.include.iter().any(|pat| pat.matches(p)))
            && !self.exclude.iter().any(|pat| pat.matches(p))
    }

    /// Every pattern matches some entry point of `ir`: a pattern that
    /// matches none is a typo, and an `include` typo would leave nothing
    /// in scope, so every promise would hold on nothing.
    pub fn validate(&self, ir: &Ir) -> Result<(), String> {
        if self.is_empty() {
            return Ok(());
        }
        let lists = [("include", &self.include), ("exclude", &self.exclude)];
        for (list, patterns) in lists {
            for pat in patterns {
                if !ir.processes.iter().any(|p| pat.matches(p)) {
                    return Err(format!(
                        "anabasis.toml: [scope] {list} {pat} matches no entry point"
                    ));
                }
            }
        }
        if !ir.processes.iter().any(|p| self.admits(p)) {
            return Err(
                "anabasis.toml: [scope] leaves no entry point in scope: every promise would hold on nothing"
                    .into(),
            );
        }
        // A consumer an outbox feeds runs only for the messages a create
        // wrote: leaving out an entry point that creates them could leave
        // the consumer with no message, and its promises would hold on no
        // run of it. So it keeps every one.
        for p in ir.processes.iter().filter(|p| self.admits(p)) {
            let Some(d) = &p.delivery else { continue };
            if let Some(q) = ir
                .processes
                .iter()
                .find(|q| !self.admits(q) && creates(&q.body, &d.entity))
            {
                return Err(format!(
                    "anabasis.toml: [scope] keeps {}, which runs only for the {} rows other entry points create, and leaves out {}, which creates them: the consumer could never run; keep {} in scope, or leave {} out too",
                    p.id, d.entity, q.id, q.id, p.id
                ));
            }
        }
        Ok(())
    }

    /// `ir` with only the processes in scope. A field no write in scope
    /// sets is no longer `set_later`: a lookup by it may then find a row
    /// at any time, as if the setters left out had run, which only adds
    /// behaviours (otherwise the lookups would never find one, and their
    /// promises would hold on no run).
    pub(crate) fn apply(&self, ir: &Ir) -> Ir {
        let processes: Vec<Process> = ir
            .processes
            .iter()
            .filter(|p| self.admits(p))
            .cloned()
            .collect();
        let mut entities = ir.entities.clone();
        for e in &mut entities {
            e.set_later
                .retain(|f| processes.iter().any(|p| sets(&p.body, &e.name, f)));
        }
        Ir {
            entities,
            processes,
            ..ir.clone()
        }
    }
}

/// Whether some statement in `ops` creates a row of `entity`.
fn creates(ops: &[Op], entity: &str) -> bool {
    ops.iter().any(|op| match op {
        Op::Create { entity: e, .. } => e == entity,
        Op::Transaction { body, .. } | Op::ForEach { body, .. } => creates(body, entity),
        Op::If {
            then, otherwise, ..
        } => creates(then, entity) || creates(otherwise, entity),
        _ => false,
    })
}

/// Whether some write in `ops` sets `field` of `entity`.
fn sets(ops: &[Op], entity: &str, field: &str) -> bool {
    ops.iter().any(|op| match op {
        Op::Write {
            entity: e, sets, ..
        } => e == entity && sets.iter().any(|f| f == field),
        Op::Transaction { body, .. } | Op::ForEach { body, .. } => sets(body, entity, field),
        Op::If {
            then, otherwise, ..
        } => sets(then, entity, field) || sets(otherwise, entity, field),
        _ => false,
    })
}

/// Whether `text` matches `pat`, where `*` is any run of characters.
fn glob(pat: &str, text: &str) -> bool {
    let Some((first, rest)) = pat.split_once('*') else {
        return pat == text;
    };
    let Some(mut left) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = rest.split('*').collect();
    let (last, middle) = parts.split_last().expect("split gives one part at least");
    for part in middle {
        match left.find(part) {
            Some(i) => left = &left[i + part.len()..],
            None => return false,
        }
    }
    left.len() >= last.len() && left.ends_with(last)
}

#[cfg(test)]
mod tests {
    use super::glob;

    #[test]
    fn a_star_matches_any_run_of_characters() {
        assert!(glob("Admin*", "AdminPaymentsController"));
        assert!(glob("*Controller", "AdminPaymentsController"));
        assert!(glob("Admin*Controller", "AdminController"));
        assert!(glob("POST /webhooks/*", "POST /webhooks/provider/v2"));
        assert!(glob("/a/*/b", "/a/x/y/b"));
        assert!(glob("*", ""));
        assert!(!glob("Admin*", "PaymentsController"));
        assert!(!glob("a*b*c", "abxc b"));
        assert!(!glob("ab*ba", "aba"));
        assert!(!glob("Orders", "OrdersController"));
    }
}
