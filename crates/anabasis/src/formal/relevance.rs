//! Which internal actions can make a difference.
//!
//! An internal action that changes nothing that is read, checked, or looked at by another action
//! that matters can be taken out of any behavior: what is left is a behavior that looks the same.
//! So it need not be searched, and the orders in which such actions happen need not be tried. What
//! an action reads and changes is told from its text (`everystate::stepmemo::footprint`), never too
//! little; when it cannot be told, every action matters.

use everystate::model::Model;
use everystate::stepmemo::{Footprint, footprint, state_reads};

pub(crate) struct Relevance {
    footprints: Vec<Option<Footprint>>,
    nvars: usize,
}

/// The variables that matter, and the internal actions that may change one of them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Relevant {
    pub(crate) vars: Vec<bool>,
    /// By index in `Model::actions`.
    pub(crate) actions: Vec<bool>,
}

impl Relevance {
    pub(crate) fn of(model: &Model) -> Self {
        let nvars = model.vars.len();
        let each = model.actions.iter();
        Self {
            footprints: each.map(|a| footprint(model.ev, a, nvars)).collect(),
            nvars,
        }
    }

    /// What decides whether the actions `asked` are enabled and what they do, and the values of
    /// `vars`, while only the `internal` actions happen.
    pub(crate) fn to(
        &self,
        asked: impl IntoIterator<Item = usize>,
        mut vars: Vec<bool>,
        internal: &[bool],
    ) -> Relevant {
        let all = || Relevant {
            vars: vec![true; self.nvars],
            actions: internal.to_vec(),
        };
        let mut actions = vec![false; internal.len()];
        for action in asked {
            let Some(own) = &self.footprints[action] else {
                return all();
            };
            add(&mut vars, &own.reads);
        }
        loop {
            let mut grew = false;
            for (i, own) in self.footprints.iter().enumerate() {
                if !internal[i] || actions[i] {
                    continue;
                }
                let Some(own) = own else { return all() };
                if own.writes.iter().zip(&vars).any(|(w, v)| *w && *v) {
                    add(&mut vars, &own.reads);
                    actions[i] = true;
                    grew = true;
                }
            }
            if !grew {
                return Relevant { vars, actions };
            }
        }
    }
}

fn add(to: &mut [bool], from: &[bool]) {
    to.iter_mut().zip(from).for_each(|(to, from)| *to |= from);
}

/// The names of `hidden` that can make a difference to a check of a trace that reads the variables
/// `read` and names the actions `named`. `None` when that cannot be told.
pub(super) fn relevant_hidden(
    model: &Model,
    hidden: &[String],
    read: &[&str],
    named: &[&str],
) -> Option<Vec<String>> {
    let nvars = model.vars.len();
    let mut vars = vec![false; nvars];
    for name in read {
        vars[model
            .vars
            .iter()
            .position(|v| v.name.to_string() == *name)?] = true;
    }
    let checked = [
        &model.invariants,
        &model.implied_inits,
        &model.implied_actions,
        &model.constraints,
        &model.action_constraints,
    ];
    for rule in checked.into_iter().flatten() {
        for var in state_reads(model.ev, rule, nvars)? {
            vars[var] = true;
        }
    }
    let names = || model.actions.iter().map(|a| a.part_name());
    let is_hidden = |name: &str| hidden.iter().any(|h| h == name) && !named.contains(&name);
    let internal: Vec<bool> = names().map(is_hidden).collect();
    let others = (0..internal.len()).filter(|i| !internal[*i]);
    let relevant = Relevance::of(model).to(others, vars, &internal);
    let matters = |name: &String| {
        !is_hidden(name) || names().zip(&relevant.actions).any(|(n, r)| *r && n == name)
    };
    Some(hidden.iter().filter(|h| matters(h)).cloned().collect())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use everystate::conform::{ConformOptions, check_trace};
    use serde_json::json;

    use super::*;
    use crate::config::FormalDefaults;
    use crate::formal::{FormalLoadError, load_model, run_in_everystate_thread};
    use crate::spec::FormalSpec;

    /// `edit` changes the text of the fixture `WalletOutbox`.
    fn with_outbox<T: Send + 'static>(
        edit: impl Fn(String) -> String,
        test: impl FnOnce(&Model) -> T + Send + 'static,
    ) -> T {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/corpus");
        let dir = tempfile::tempdir().unwrap();
        let read = |file: &str| std::fs::read_to_string(fixtures.join(file)).unwrap();
        let tla = edit(read("WalletOutbox.tla"));
        std::fs::write(dir.path().join("WalletOutbox.tla"), tla).unwrap();
        let small = read("WalletOutbox.cfg")
            .replace("{mail, push, audit}", "{mail}")
            .replace("Steps = 8", "Steps = 2");
        std::fs::write(dir.path().join("WalletOutbox.cfg"), small).unwrap();
        let formal: FormalSpec = serde_yaml::from_str("spec: WalletOutbox.tla").unwrap();
        run_in_everystate_thread(move || {
            let roots = vec![dir.path().to_path_buf()];
            let loaded = load_model(&formal, &FormalDefaults::default(), &roots)?;
            Ok::<_, FormalLoadError>(test(&loaded.model))
        })
        .unwrap()
    }

    fn kept(model: &Model, read: &[&str], named: &[&str]) -> Option<usize> {
        relevant_hidden(model, &["Deliver".to_string()], read, named).map(|k| k.len())
    }

    #[test]
    fn an_internal_action_matters_when_something_looks_at_what_it_changes() {
        with_outbox(
            |t| t,
            |model| {
                assert_eq!(kept(model, &["status", "available"], &["Refund"]), Some(0));
                // It is read, or named.
                assert_eq!(kept(model, &["sent"], &[]), Some(1));
                assert_eq!(kept(model, &["status"], &["Deliver"]), Some(1));
                assert_eq!(kept(model, &["nothing"], &[]), None);
            },
        );
        // Each of these makes another action look at what was sent.
        for (from, to) in [
            (
                "    /\\ refunds[t] = 0\n",
                "    /\\ refunds[t] = 0\n    /\\ Told(t)\n",
            ),
            (
                "    /\\ refunds[t] = 0\n",
                "    /\\ refunds[t] = IF Told(t) THEN 0 ELSE 1\n",
            ),
            (
                "![t] = \"REFUNDED\"]",
                "![t] = IF Told(t) THEN \"REFUNDED\" ELSE @]",
            ),
            // A tuple around a variable is another value, and so a change.
            (
                "    /\\ UNCHANGED <<debits, sent>>",
                "    /\\ UNCHANGED debits\n    /\\ sent' = <<sent>>",
            ),
            (
                "    /\\ UNCHANGED <<debits, sent>>",
                "    /\\ UNCHANGED debits\n    /\\ sent' = Told(t)",
            ),
        ] {
            let edit = move |tla: String| {
                assert!(tla.contains(from));
                let told = "Told(t) == \\A c \\in Channels : sent[t][c] = Steps\n\nRefund(t) ==";
                tla.replace(from, to).replace("Refund(t) ==", told)
            };
            with_outbox(edit, |model| {
                assert_eq!(kept(model, &["status"], &[]), Some(1));
            });
        }
        // The frame of an action, said in another way, changes nothing.
        for frame in [
            "sent' = sent",
            "UNCHANGED sent",
            "UNCHANGED <<sent, <<>>>>",
            "<<sent, available>>' = <<sent, available>>",
            "Quiet",
        ] {
            let edit = move |tla: String| {
                tla.replace(
                    "    /\\ UNCHANGED <<debits, sent>>",
                    &format!("    /\\ UNCHANGED debits\n    /\\ {frame}"),
                )
                .replace("Refund(t) ==", "Quiet == sent' = sent\n\nRefund(t) ==")
            };
            with_outbox(edit, move |model| {
                assert_eq!(kept(model, &["status"], &[]), Some(0), "{frame}");
            });
        }
    }

    /// Every trace of three observations over a few values has the same answer with the deliveries
    /// and without them.
    #[test]
    fn leaving_out_what_does_not_matter_changes_no_answer() {
        let answers = with_outbox(
            |t| t,
            |model| {
                let states = [
                    ("NONE", 10),
                    ("PROCESSING", 6),
                    ("APPROVED", 6),
                    ("FAILED", 10),
                    ("REFUNDED", 9),
                    ("REFUNDED", 6),
                ];
                let actions = [
                    None,
                    Some("OpenAndDebit"),
                    Some("Approve"),
                    Some("FailAndReverse"),
                    Some("Refund"),
                ];
                let line = |action: Option<&str>, (status, available): (&str, i64)| {
                    let state =
                        json!({ "available": available, "status": { "t1": status, "...": 0 } });
                    match action {
                        Some(action) => {
                            json!({ "action": action, "params": ["t1"], "state": state })
                        }
                        None => json!({ "state": state }),
                    }
                    .to_string()
                };
                let answer = |trace: &str, hidden: &[&str]| {
                    let options = ConformOptions {
                        hidden: 8,
                        hidden_actions: Some(hidden.iter().map(|h| h.to_string()).collect()),
                        stutter: true,
                        ..ConformOptions::default()
                    };
                    let report = check_trace(model, trace, &options);
                    (report.status, report.matched)
                };
                let mut answers = std::collections::BTreeMap::new();
                for hidden in [&["Deliver"][..], &["Deliver", "Approve"]] {
                    for (a, s) in actions.iter().flat_map(|a| states.map(|s| (*a, s))) {
                        for (b, t) in actions.iter().flat_map(|b| states.map(|t| (*b, t))) {
                            let trace = [line(None, states[0]), line(a, s), line(b, t)].join("\n");
                            let full = answer(&trace, hidden);
                            assert_eq!(full, answer(&trace, &hidden[1..]), "{trace}");
                            *answers.entry(full.0).or_insert(0) += 1;
                        }
                    }
                }
                answers
            },
        );
        assert!(answers["conforms"] > 5, "{answers:?}");
        assert!(answers["mismatch"] > 5, "{answers:?}");
    }
}
