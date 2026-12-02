//! The score of a run and its text report (`docs/stryker.md`, "The
//! report").

use super::Report;

/// The report for people: the counts, the score, then every mutant under
/// its status, the undetected ones first.
pub fn render(report: &Report) -> String {
    let _ = report;
    String::new()
}
