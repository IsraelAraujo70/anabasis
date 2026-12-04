//! What each call site of the project ran (#66): one target, several (a
//! callee chosen at run time among known ones, each an alternative of the
//! IR), or havoc (a callee the extractor cannot follow, with database access
//! at stake). A site counts once, however many times the run reaches it:
//! the targets of all its runs together.

use std::collections::{BTreeMap, BTreeSet};

use oxc_span::Span;

use super::Extractor;
use crate::check::report::CallCounts;
use crate::project::FileId;

#[derive(Default, Clone)]
pub(crate) struct Callees {
    /// By file and span: `a().b()` and `a()` start at the same place.
    sites: BTreeMap<(FileId, u32, u32), Site>,
}

#[derive(Default, Clone)]
struct Site {
    targets: BTreeSet<usize>,
    havoc: bool,
}

impl Callees {
    pub(crate) fn counts(&self) -> CallCounts {
        let mut counts = CallCounts::default();
        for site in self.sites.values() {
            if site.havoc {
                counts.havoc += 1;
            } else if site.targets.len() == 1 {
                counts.one += 1;
            } else {
                counts.several += 1;
            }
        }
        counts
    }
}

impl Extractor<'_, '_> {
    /// The call at `span` ran the project function with this key.
    pub(crate) fn call_resolved(&mut self, span: Span, target: usize) {
        let at = (self.file(), span.start, span.end);
        self.callees
            .sites
            .entry(at)
            .or_default()
            .targets
            .insert(target);
    }

    /// The call at `span` became havoc: its callee is not followed.
    pub(crate) fn call_havoc(&mut self, span: Span) {
        let at = (self.file(), span.start, span.end);
        self.callees.sites.entry(at).or_default().havoc = true;
    }
}
