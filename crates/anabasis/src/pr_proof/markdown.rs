//! GitHub-safe Markdown rendering (`pr-proof.md`, <= 60_000 chars) and sanitization
//! helpers for `anabasis pr-proof`.

use std::sync::LazyLock;

use regex::Regex;

use crate::mutant::MutantVerdict;
use crate::pair::PairVerdict;
use crate::redact;

use super::schema::{FormalModelDelta, LayerStatus, MAX_PR_PROOF_MARKDOWN_CHARS, PrProofBundle};

/// Zero-width space inserted to neutralize GitHub auto-links (`@user`, `#123`, `://`, `www.`).
const ZERO_WIDTH_SPACE: char = '\u{200B}';

static WWW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(www)\.").expect("static regex"));

pub(super) fn render_bundle_markdown(bundle: &PrProofBundle) -> String {
    let commit_short = bundle
        .sha
        .as_deref()
        .map(|s| short_prefix(s, 9))
        .unwrap_or("unknown");
    let hash_short = short_prefix(&bundle.bundle_sha256, 12);
    let audit_badge = if bundle.redaction_audit.clean {
        format!(
            "`CLEAN` ({} file(s) scanned)",
            bundle.redaction_audit.files_scanned
        )
    } else {
        format!(
            "`FAILED` ({} finding(s) in {} file(s))",
            bundle.redaction_audit.findings_count, bundle.redaction_audit.files_scanned
        )
    };

    let mut md = format!(
        "# Anabasis PR Proof — **{}**\n\n",
        bundle.overall_status.badge()
    );

    if let Some(title) = &bundle.title {
        md.push_str(&format!("> {}\n\n", md_prose(title, 200)));
    }

    md.push_str(&format!(
        "- **Verdict:** `{}` (exit `{}`)\n",
        bundle.overall_status.badge(),
        bundle.exit_code
    ));
    md.push_str(&format!(
        "- **Commit:** {}\n",
        md_inline_code(commit_short, 40)
    ));
    md.push_str(&format!(
        "- **Bundle SHA-256:** {}\n",
        md_inline_code(hash_short, 64)
    ));
    md.push_str(&format!("- **Redaction Audit:** {audit_badge}\n"));

    if !bundle.failure_reasons.is_empty() {
        md.push_str("\n## Failure Reasons\n\n");
        for reason in &bundle.failure_reasons {
            md.push_str(&format!("- {}\n", md_prose(reason, 240)));
        }
    }

    // Layer summary table (scannable in 10 seconds)
    md.push_str("\n## Verification Summary\n\n");
    md.push_str("| Layer | Status | Summary |\n");
    md.push_str("| --- | --- | --- |\n");

    if !bundle.pairs.is_empty() {
        let valid_count = bundle
            .pairs
            .iter()
            .filter(|p| p.verdict == PairVerdict::Valid)
            .count();
        let status = aggregate_layer_statuses(bundle.pairs.iter().map(|p| p.status));
        let labels = join_limited_codes(bundle.pairs.iter().map(|p| p.spec_id.as_str()), 5, 48);
        md.push_str(&format!(
            "| Pair | `{}` | {}/{} Valid ({labels}) |\n",
            status.as_str(),
            valid_count,
            bundle.pairs.len()
        ));
    }

    if !bundle.mutants.is_empty() {
        let kills = bundle
            .mutants
            .iter()
            .filter(|m| m.verdict == MutantVerdict::Kills)
            .count();
        let status = aggregate_layer_statuses(bundle.mutants.iter().map(|m| m.status));
        let labels = join_limited_codes(bundle.mutants.iter().map(|m| m.spec_id.as_str()), 5, 48);
        md.push_str(&format!(
            "| Mutant | `{}` | {}/{} Kills ({labels}) |\n",
            status.as_str(),
            kills,
            bundle.mutants.len()
        ));
    }

    if !bundle.mutant_suites.is_empty() {
        let status = aggregate_layer_statuses(bundle.mutant_suites.iter().map(|m| m.status));
        let detail = if bundle.mutant_suites.len() == 1 {
            let ms = &bundle.mutant_suites[0];
            format!(
                "Combined **{:.2}%** · Formal **{:.2}%** · Concrete **{:.2}%** ({}/{} evaluated, {} survived)",
                ms.scores.combined_score_pct,
                ms.scores.formal_score_pct,
                ms.scores.concrete_score_pct,
                ms.scores.evaluated_mutants,
                ms.scores.total_mutants,
                ms.scores.survived,
            )
        } else {
            let total_eval: usize = bundle
                .mutant_suites
                .iter()
                .map(|m| m.scores.evaluated_mutants)
                .sum();
            let total_survived: usize =
                bundle.mutant_suites.iter().map(|m| m.scores.survived).sum();
            let combined_killed: usize = bundle
                .mutant_suites
                .iter()
                .map(|m| {
                    m.scores.killed_by_both
                        + m.scores.killed_by_formal_only
                        + m.scores.killed_by_concrete_only
                })
                .sum();
            let formal_killed: usize = bundle
                .mutant_suites
                .iter()
                .map(|m| m.scores.killed_by_both + m.scores.killed_by_formal_only)
                .sum();
            let concrete_killed: usize = bundle
                .mutant_suites
                .iter()
                .map(|m| m.scores.killed_by_both + m.scores.killed_by_concrete_only)
                .sum();
            format!(
                "{} suites · Combined **{:.2}%** · Formal **{:.2}%** · Concrete **{:.2}%** ({total_eval} evaluated, {total_survived} survived)",
                bundle.mutant_suites.len(),
                pct_two_dec(combined_killed, total_eval),
                pct_two_dec(formal_killed, total_eval),
                pct_two_dec(concrete_killed, total_eval),
            )
        };
        md.push_str(&format!(
            "| Formal Mutation Score | `{}` | {detail} |\n",
            status.as_str()
        ));
    }

    if let Some(suite) = &bundle.suite {
        let by_cause = if suite.causes.is_empty() {
            String::new()
        } else {
            format!("; by cause: {}", suite.causes.describe())
        };
        md.push_str(&format!(
            "| Suite | `{}` | {}/{} passed ({} failed, {} flaky, {} inconclusive, {} not run){by_cause} |\n",
            suite.status.as_str(),
            suite.passed,
            suite.total,
            suite.failed,
            suite.flaky,
            suite.inconclusive,
            suite.not_run
        ));
    }

    if let Some(fc) = &bundle.formal_coverage {
        let preview = if fc.models.is_empty() {
            "no TLA+ models reported".to_string()
        } else {
            fc.models
                .iter()
                .take(3)
                .map(format_model_delta_inline)
                .collect::<Vec<_>>()
                .join("; ")
        };
        let more = if fc.models.len() > 3 {
            format!(" (+{} more)", fc.models.len() - 3)
        } else {
            String::new()
        };
        md.push_str(&format!(
            "| Formal Coverage Delta | `{}` | {preview}{more} |\n",
            fc.status.as_str()
        ));
    }

    if let Some(explore) = &bundle.explore {
        let cov_str = explore
            .coverage_pct
            .map(|c| format!(", {c:.1}% cov"))
            .unwrap_or_default();
        md.push_str(&format!(
            "| Explore | `{}` | {}: {} iters, {} states{cov_str}, {} bug(s) |\n",
            explore.status.as_str(),
            md_inline_code(&explore.spec, 64),
            explore.iterations,
            explore.unique_states,
            explore.bugs_found
        ));
    }

    // Per-model TLA+ formal coverage delta table
    if let Some(fc) = &bundle.formal_coverage
        && !fc.models.is_empty()
    {
        md.push_str("\n## Formal TLA+ Coverage Delta\n\n");
        md.push_str(
            "| Model | Coverage (Before → After) | Delta | Newly Covered | Lost | Remaining Uncovered |\n",
        );
        md.push_str("| --- | --- | ---: | --- | --- | --- |\n");

        for model in &fc.models {
            let mut cov_cell = match (
                model.baseline_covered,
                model.baseline_total,
                model.baseline_pct,
            ) {
                (Some(bc), Some(bt), Some(bp)) => format!(
                    "{bc}/{bt} ({bp:.1}%) → {}/{} ({:.1}%)",
                    model.current_covered, model.current_total, model.current_pct
                ),
                _ => format!(
                    "{}/{} ({:.1}%)",
                    model.current_covered, model.current_total, model.current_pct
                ),
            };
            for (actions, what) in [
                (&model.inferred_actions, "only inferred"),
                (&model.simulated_actions, "only simulated"),
            ] {
                if !actions.is_empty() {
                    cov_cell.push_str(&format!(" + {} {what}", actions.len()));
                }
            }
            let delta_cell = match model.delta_pp {
                Some(d) => {
                    let flag = if model.regressed { " (regressed)" } else { "" };
                    format!("{d:+.1} pp{flag}")
                }
                None => "—".to_string(),
            };
            let gained_cell = if model.newly_covered_actions.is_empty() {
                "—".to_string()
            } else {
                join_limited_codes(
                    model.newly_covered_actions.iter().map(String::as_str),
                    6,
                    48,
                )
            };
            let lost_cell = if model.lost_actions.is_empty() {
                "—".to_string()
            } else {
                join_limited_codes(model.lost_actions.iter().map(String::as_str), 6, 48)
            };
            let rem_cell = format_remaining_witnesses_cell(model);

            md.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} |\n",
                md_inline_code(&model.spec, 80),
                cov_cell,
                delta_cell,
                gained_cell,
                lost_cell,
                rem_cell
            ));
        }
    }

    // Explore shrunk repros (if any)
    if let Some(explore) = &bundle.explore
        && !explore.shrunk_repros.is_empty()
    {
        md.push_str("\n## Exploration Repros\n\n");
        for repro in explore.shrunk_repros.iter().take(20) {
            let inv = repro
                .invariant
                .as_deref()
                .map(|i| format!(" · invariant {}", md_inline_code(i, 64)))
                .unwrap_or_default();
            let steps = repro
                .steps
                .map(|s| format!(" · {s} step(s)"))
                .unwrap_or_default();
            let path = repro
                .path
                .as_deref()
                .map(|p| format!(" · {}", md_inline_code(p, 120)))
                .unwrap_or_default();
            md.push_str(&format!(
                "- {}{inv}{steps}{path}\n",
                md_inline_code(&repro.label, 80)
            ));
        }
    }

    // Redaction audit findings (only metadata, never leaked secrets)
    if !bundle.redaction_audit.clean {
        md.push_str("\n## Redaction Audit Findings\n\n");
        md.push_str("| Artifact | Rule | Line |\n");
        md.push_str("| --- | --- | ---: |\n");
        for finding in bundle.redaction_audit.findings.iter().take(50) {
            md.push_str(&format!(
                "| {} | `{}` | {} |\n",
                md_inline_code(&finding.path, 120),
                finding.rule.as_str(),
                finding.line
            ));
        }
    }

    // Relative links to included replays
    if !bundle.replays.is_empty() {
        md.push_str("\n## Replays\n\n");
        for link in bundle.replays.iter().take(50) {
            let html_md = format_safe_md_link(&link.html_path);
            let md_extra = link
                .md_path
                .as_deref()
                .map(|p| format!(" · {}", format_safe_md_link(p)))
                .unwrap_or_default();
            md.push_str(&format!(
                "- **{}** (`{}`): {html_md}{md_extra}\n",
                md_prose(&link.label, 80),
                link.source_kind.as_str(),
            ));
        }
    }

    // Manifest footer
    md.push_str(&format!(
        "\n---\n*{} file(s) hashed · `bundle_sha256={}`. The hash is not a signature: it shows a change \
         made after this was built, not who built it or that the results are true.*\n",
        bundle.manifest.len(),
        md_code_inner(&bundle.bundle_sha256, 64)
    ));

    // Single-exit redaction + hard character ceiling (guaranteed <= MAX_PR_PROOF_MARKDOWN_CHARS).
    let capped = redact::text(&redact::marked(&md, MAX_PR_PROOF_MARKDOWN_CHARS - 2), &[]);
    if capped.ends_with('\n') {
        capped
    } else {
        format!("{capped}\n")
    }
}

fn aggregate_layer_statuses(iter: impl Iterator<Item = LayerStatus>) -> LayerStatus {
    let mut has_inconclusive = false;
    let mut has_findings = false;
    for s in iter {
        match s {
            LayerStatus::Fail => return LayerStatus::Fail,
            LayerStatus::Inconclusive => has_inconclusive = true,
            LayerStatus::FindingsReported => has_findings = true,
            LayerStatus::Pass => {}
        }
    }
    if has_inconclusive {
        LayerStatus::Inconclusive
    } else if has_findings {
        LayerStatus::FindingsReported
    } else {
        LayerStatus::Pass
    }
}

fn pct_two_dec(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        ((num as f64) * 100.0 / (den as f64) * 100.0).round() / 100.0
    }
}

fn format_model_delta_inline(m: &FormalModelDelta) -> String {
    match (
        m.baseline_covered,
        m.baseline_total,
        m.baseline_pct,
        m.delta_pp,
    ) {
        (Some(bc), Some(bt), Some(bp), Some(d)) => format!(
            "{}: {bc}/{bt} ({bp:.1}%) → {}/{} ({:.1}%) ({d:+.1} pp)",
            md_inline_code(&m.spec, 64),
            m.current_covered,
            m.current_total,
            m.current_pct
        ),
        _ => format!(
            "{}: {}/{} ({:.1}%)",
            md_inline_code(&m.spec, 64),
            m.current_covered,
            m.current_total,
            m.current_pct
        ),
    }
}

fn format_remaining_witnesses_cell(model: &FormalModelDelta) -> String {
    if model.remaining_uncovered == 0 {
        return "0".to_string();
    }
    let witness_previews: Vec<String> = model
        .remaining_witnesses
        .iter()
        .take(2)
        .map(|w| match &w.witness_path {
            Some(path) => format!(
                "{}: {}",
                md_inline_code(&w.action, 40),
                md_inline_code(path, 80)
            ),
            None => md_inline_code(&w.action, 40),
        })
        .collect();
    if witness_previews.is_empty() {
        model.remaining_uncovered.to_string()
    } else {
        format!(
            "{} ({})",
            model.remaining_uncovered,
            witness_previews.join("; ")
        )
    }
}

fn join_limited_codes<'a>(
    items: impl Iterator<Item = &'a str>,
    limit: usize,
    item_max: usize,
) -> String {
    let all: Vec<&str> = items.collect();
    let shown: Vec<String> = all
        .iter()
        .take(limit)
        .map(|s| md_inline_code(s, item_max))
        .collect();
    if all.len() > limit {
        format!("{} (+{} more)", shown.join(", "), all.len() - limit)
    } else {
        shown.join(", ")
    }
}

fn short_prefix(s: &str, max_bytes: usize) -> &str {
    let end = s.len().min(max_bytes);
    if s.is_char_boundary(end) {
        &s[..end]
    } else {
        s
    }
}

fn format_safe_md_link(rel: &str) -> String {
    let clean = redact::text(&redact::marked(rel, 240), &[])
        .replace(['\r', '\n', ')', '(', ']', '[', '`', '|', '<', '>'], "")
        .replace('@', &format!("@{ZERO_WIDTH_SPACE}"))
        .replace('#', &format!("#{ZERO_WIDTH_SPACE}"));
    format!("[`{clean}`]({clean})")
}

pub(super) fn md_prose(text: &str, max: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded = redact::text(&redact::marked(&single_line, max), &[]);
    let no_scheme = bounded.replace("://", ":\u{200B}//");
    let no_www = WWW_RE.replace_all(&no_scheme, "$1\u{200B}.");

    let mut out = String::with_capacity(no_www.len());
    for c in no_www.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '@' | '#' => {
                out.push(c);
                out.push(ZERO_WIDTH_SPACE);
            }
            '|' => out.push('│'),
            '`' => out.push('\''),
            '\\' | '*' | '_' | '[' | ']' | '~' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

pub(super) fn md_code_inner(text: &str, max: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded = redact::text(&redact::marked(&single_line, max), &[]);
    let no_scheme = bounded.replace("://", ":\u{200B}//");
    let no_www = WWW_RE.replace_all(&no_scheme, "$1\u{200B}.");
    let mut out = String::with_capacity(no_www.len());
    for c in no_www.chars() {
        match c {
            '`' => out.push('\''),
            '|' => out.push('│'),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '@' | '#' => {
                out.push(c);
                out.push(ZERO_WIDTH_SPACE);
            }
            c => out.push(c),
        }
    }
    out
}

fn md_inline_code(text: &str, max: usize) -> String {
    format!("`{}`", md_code_inner(text, max))
}
