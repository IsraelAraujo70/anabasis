//! Before/after commit pair verification (`anabasis pair`): executes the same
//! reproduction twice on `--before` (bug commit) and twice on `--after` (fix
//! commit), each from clean state, producing `pair.json`, `card.md`, and
//! dual-track `replay.{json,html,md}`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::formal::FormalStatus;
use crate::lifecycle::{
    RunOnceOptions, SlotReservation, Workbench, create_unique_dir, utc_timestamp,
};
use crate::redact;
use crate::replay::{self, ReplayCommand, ReplayExecution, ReplayIndex};
use crate::runner::{FORGED_IP_NOTICE, FormalSummary, Outcome, RunResult};
use crate::spec::ReproductionSpec;

/// Number of independent clean-state runs executed per side in `pair` and `mutant`.
pub const RUNS_PER_SIDE: usize = 2;

/// Comparison side for `pair` (`before`/`after`) and `mutant` (`clean`/`mutant`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunSide {
    Before,
    After,
    Clean,
    Mutant,
}

impl RunSide {
    /// Directory prefix and replay `side` identifier (`before`, `after`, `clean`, `mutant`).
    pub fn dir_prefix(self) -> &'static str {
        match self {
            RunSide::Before => "before",
            RunSide::After => "after",
            RunSide::Clean => "clean",
            RunSide::Mutant => "mutant",
        }
    }

    /// Human-readable label used in `replay.json` (e.g. `"before 1"`, `"mutant 2"`).
    pub fn label(self, n: usize) -> String {
        format!("{} {n}", self.dir_prefix())
    }
}

/// Overall verdict of a before/after pair verification (Contract Section 6.2–6.3).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum PairVerdict {
    /// 2× `Fail` on `before` and 2× `Pass` on `after`.
    Valid,
    /// Passed on `before` (bug was not reproduced).
    DoesNotFailBefore,
    /// Failed on `after` (fix did not pass the reproduction).
    DoesNotPassAfter,
    /// Non-deterministic outcomes across the two runs on at least one side.
    Flaky,
    /// Environment/lifecycle error or inconclusive formal status on any run.
    Inconclusive,
}

impl PairVerdict {
    /// Classifies `before` and `after` run outcomes according to the v2 verdict matrix.
    ///
    /// `Valid` strictly requires at least [`RUNS_PER_SIDE`] `Fail` outcomes on `before`
    /// and [`RUNS_PER_SIDE`] `Pass` outcomes on `after`, with zero `Inconclusive` runs.
    pub fn from_outcomes(before: &[Outcome], after: &[Outcome]) -> Self {
        let incomplete =
            |rs: &[Outcome]| rs.len() < RUNS_PER_SIDE || rs.contains(&Outcome::Inconclusive);
        if incomplete(before) || incomplete(after) {
            return Self::Inconclusive;
        }
        let uniform = |rs: &[Outcome]| rs.windows(2).all(|w| w[0] == w[1]);
        if !uniform(before) || !uniform(after) {
            return Self::Flaky;
        }
        if before[0] == Outcome::Pass {
            return Self::DoesNotFailBefore;
        }
        if after[0] == Outcome::Fail {
            return Self::DoesNotPassAfter;
        }
        Self::Valid
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "Valid",
            Self::DoesNotFailBefore => "DoesNotFailBefore",
            Self::DoesNotPassAfter => "DoesNotPassAfter",
            Self::Flaky => "Flaky",
            Self::Inconclusive => "Inconclusive",
        }
    }

    /// Maps the pair verdict to the v2 CLI exit code contract (Section 6.3).
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Valid => crate::cli::EXIT_OK,
            Self::DoesNotFailBefore | Self::DoesNotPassAfter | Self::Flaky => crate::cli::EXIT_FAIL,
            Self::Inconclusive => crate::cli::EXIT_INCONCLUSIVE,
        }
    }
}

/// One clean-state execution belonging to a `pair` or `mutant` run.
#[derive(Debug, Clone, Serialize)]
pub struct PairRun {
    pub side: RunSide,
    pub n: usize,
    pub sha: String,
    pub slot: u8,
    #[serde(flatten)]
    pub run: RunResult,
}

/// Complete redacted output of `anabasis pair`, serialized to `pair.json` and stdout.
#[derive(Debug, Clone, Serialize)]
pub struct PairOutput {
    pub spec_id: String,
    pub title: String,
    pub source: String,
    pub before_sha: String,
    pub after_sha: String,
    pub verdict: PairVerdict,
    pub forged_ip: bool,
    pub runs: Vec<PairRun>,
    pub reserve_ms: u128,
    pub total_ms: u128,
    pub evidence_dir: PathBuf,
    pub card_path: PathBuf,
    /// Path to generated `replay.html` inside `evidence_dir` (omitted if replay failed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<PathBuf>,
}

/// Executes `anabasis pair`: 2× clean runs on `before_ref` and 2× clean runs on
/// `after_ref`, writing `pair.json`, `card.md`, and `replay.{json,html,md}` to a
/// unique directory `<workdir>/evidence/pair-<timestamp>-<id>/`.
pub fn run_pair(
    workbench: &Workbench,
    spec: &ReproductionSpec,
    before_ref: &str,
    after_ref: &str,
    source_override: Option<&str>,
    spec_dir: Option<&Path>,
) -> Result<PairOutput> {
    if workbench.repo.is_none() {
        bail!("'anabasis pair' requires Level 2 configuration with 'repo' (or --repo)");
    }

    let started = Instant::now();
    let before_sha = workbench.resolve_sha(before_ref)?;
    let after_sha = workbench.resolve_sha(after_ref)?;
    let effective_source = source_override.unwrap_or(&spec.source).to_string();

    let evidence_dir = create_unique_dir(
        &workbench.evidence_root(),
        &format!("pair-{}-{}", utc_timestamp(), spec.id),
    )?;

    let mut runs = Vec::with_capacity(RUNS_PER_SIDE * 2);
    let reserve_ms: u128;

    // Reserve both slots concurrently when >= 2 slots are available (or both SHAs match)
    // so neither slot can be evicted mid-pair. When only 1 slot is configured, execute
    // each side sequentially so single-slot Level 2 configs still work cleanly.
    if workbench.slots >= 2 || before_sha == after_sha {
        let t_res = Instant::now();
        let reservations = workbench.reserve_slots(&[before_sha.as_str(), after_sha.as_str()])?;
        reserve_ms = t_res.elapsed().as_millis();

        for (side, reservation) in [
            (RunSide::Before, reservations[0].as_ref()),
            (RunSide::After, reservations[1].as_ref()),
        ] {
            for n in 1..=RUNS_PER_SIDE {
                runs.push(execute_side_run(
                    workbench,
                    spec,
                    reservation,
                    side,
                    n,
                    &evidence_dir,
                    None,
                    true,
                    false,
                    spec_dir,
                )?);
            }
        }
        drop(reservations);
    } else {
        let mut total_reserve_ms = 0u128;
        for (side, sha) in [
            (RunSide::Before, before_sha.as_str()),
            (RunSide::After, after_sha.as_str()),
        ] {
            let t_res = Instant::now();
            let reservations = workbench.reserve_slots(&[sha])?;
            total_reserve_ms += t_res.elapsed().as_millis();
            for n in 1..=RUNS_PER_SIDE {
                runs.push(execute_side_run(
                    workbench,
                    spec,
                    reservations[0].as_ref(),
                    side,
                    n,
                    &evidence_dir,
                    None,
                    true,
                    false,
                    spec_dir,
                )?);
            }
            drop(reservations);
        }
        reserve_ms = total_reserve_ms;
    }

    let outcomes_for = |side: RunSide| -> Vec<Outcome> {
        runs.iter()
            .filter(|r| r.side == side)
            .map(|r| r.run.outcome)
            .collect()
    };
    let verdict = PairVerdict::from_outcomes(
        &outcomes_for(RunSide::Before),
        &outcomes_for(RunSide::After),
    );

    let replay_execs: Vec<ReplayExecution> = runs
        .iter()
        .map(|r| run_to_replay_execution(r, &evidence_dir))
        .collect();
    let mut replay_index = ReplayIndex::from_spec(
        ReplayCommand::Pair,
        spec,
        verdict.as_str(),
        Vec::new(),
        replay_execs,
    );
    replay_index.source = redact::text(&effective_source, &[]);
    let replay_html =
        replay::try_write_replay_files(&evidence_dir, &replay_index).map(|o| o.html_path);

    let card_path = evidence_dir.join("card.md");
    let output = PairOutput {
        spec_id: spec.id.clone(),
        title: spec.title.clone(),
        source: redact::text(&effective_source, &[]),
        before_sha,
        after_sha,
        verdict,
        forged_ip: spec.requires.forge_origin_ip,
        runs,
        reserve_ms,
        total_ms: started.elapsed().as_millis(),
        evidence_dir: evidence_dir.clone(),
        card_path: card_path.clone(),
        replay: replay_html,
    };

    let card_text = render_card(spec, &output);
    std::fs::write(&card_path, &card_text)
        .with_context(|| format!("failed to write pair card {}", card_path.display()))?;

    let json_path = evidence_dir.join("pair.json");
    let rendered_json =
        serde_json::to_string_pretty(&output).context("failed to serialize pair.json")?;
    std::fs::write(&json_path, format!("{rendered_json}\n"))
        .with_context(|| format!("failed to write {}", json_path.display()))?;

    Ok(output)
}

/// Executes one sub-run (`<side>-<n>`) inside `parent_evidence_dir` using an already
/// reserved slot. Shared by `pair.rs` and `mutant.rs`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_side_run(
    workbench: &Workbench,
    spec: &ReproductionSpec,
    reservation: &SlotReservation,
    side: RunSide,
    n: usize,
    parent_evidence_dir: &Path,
    worktree_override: Option<&Path>,
    allow_template_create: bool,
    run_build: bool,
    spec_dir: Option<&Path>,
) -> Result<PairRun> {
    let sub_dir = parent_evidence_dir.join(format!("{}-{n}", side.dir_prefix()));
    std::fs::create_dir_all(&sub_dir)
        .with_context(|| format!("failed to create sub-run dir {}", sub_dir.display()))?;

    let run = match workbench.run_once(
        spec,
        RunOnceOptions {
            sha: Some(reservation.instance.sha.as_str()),
            reservation: Some(reservation),
            reused_containers: None,
            worktree_override,
            allow_template_create,
            out_dir: Some(&sub_dir),
            spec_dir,
            skip_formal: false,
            run_build,
            generate_replay: false,
            // Both sides of a pair always start from scratch: state must never leak across them.
            warm: None,
            fresh_environment: false,
            confirm_reused: false,
            reuse_between_schedules: false,
            service_logs: false,
        },
    ) {
        Ok(res) => res,
        Err(err) => {
            let detail = format!("clean-state run failed to start: {err:#}");
            let env_file = sub_dir.join("env.txt");
            let _ = std::fs::write(&env_file, redact::text(&detail, &[]));
            RunResult {
                spec_id: spec.id.clone(),
                outcome: Outcome::Inconclusive,
                summary: redact::text(&detail, &[]),
                evidence_dir: sub_dir.clone(),
                steps_dir: sub_dir.clone(),
                steps_file: env_file,
                duration_ms: 0,
                cause: Some(crate::cause::Cause::Environment),
                phases: Default::default(),
                warning: None,
                reused_environment: false,
                proofs: BTreeMap::new(),
                forged_ip: spec.requires.forge_origin_ip,
                formal: None,
                replay: None,
                interleave: None,
                formal_report: None,
                observations: Vec::new(),
                secrets: Vec::new(),
            }
            .redacted()
        }
    };

    Ok(PairRun {
        side,
        n,
        sha: reservation.instance.sha.clone(),
        slot: reservation.instance.slot,
        run,
    })
}

/// Converts a [`PairRun`] into a [`ReplayExecution`] referencing relative `steps.jsonl`
/// and optional `formal.json` paths under `evidence_dir`.
pub(crate) fn run_to_replay_execution(run: &PairRun, evidence_dir: &Path) -> ReplayExecution {
    let steps = replay::relative_evidence_path(&run.run.steps_file, evidence_dir, "steps.jsonl")
        .filter(|_| run.run.steps_file.is_file());
    let formal = run.run.formal.as_ref().and_then(|f| {
        replay::relative_evidence_path(&f.report_path, evidence_dir, "formal.json")
            .filter(|_| f.report_path.is_file())
    });

    ReplayExecution {
        label: run.side.label(run.n),
        side: run.side.dir_prefix().to_string(),
        sha: (!run.sha.is_empty()).then(|| run.sha.clone()),
        outcome: outcome_label(run.run.outcome).to_string(),
        summary: run.run.summary.clone(),
        duration_ms: u64::try_from(run.run.duration_ms).unwrap_or(u64::MAX),
        steps,
        formal,
        cause: run.run.cause.map(|c| c.as_str().to_string()),
    }
}

pub(crate) fn outcome_label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Pass => "Pass",
        Outcome::Fail => "Fail",
        Outcome::Inconclusive => "Inconclusive",
    }
}

pub(crate) fn formal_status_label(status: FormalStatus) -> &'static str {
    match status {
        FormalStatus::Conforms => "conforms",
        FormalStatus::Mismatch => "mismatch",
        FormalStatus::Invariant => "invariant",
        FormalStatus::Limit => "limit",
        FormalStatus::TraceError => "trace-error",
        FormalStatus::Assumption => "assumption",
        FormalStatus::Error => "error",
    }
}

pub(crate) fn format_formal_tag(formal: Option<&FormalSummary>) -> String {
    match formal {
        Some(f) => format!(
            " [TLA+: {} {}/{}]",
            formal_status_label(f.status),
            f.matched,
            f.observations
        ),
        None => String::new(),
    }
}

pub(crate) fn forged_ip_card_line(spec: &ReproductionSpec) -> String {
    if spec.requires.forge_origin_ip {
        format!("- {FORGED_IP_NOTICE}\n")
    } else {
        String::new()
    }
}

pub(crate) fn short_sha_display(sha: &str) -> &str {
    let end = sha.len().min(9);
    if sha.is_char_boundary(end) {
        &sha[..end]
    } else {
        sha
    }
}

/// Renders a concise redacted Markdown card (`card.md`, printed to stderr) summarizing
/// the before/after comparison, forged-IP notice (when active), formal status (when
/// present), and evidence directory.
pub fn render_card(spec: &ReproductionSpec, output: &PairOutput) -> String {
    let first_of = |side: RunSide| output.runs.iter().find(|r| r.side == side);

    // Extract the decisive failing proof step name on the `before` side so the `after`
    // side highlights the exact same step when it passes.
    let decisive_step = first_of(RunSide::Before)
        .filter(|r| r.run.outcome == Outcome::Fail)
        .and_then(|r| {
            r.run
                .summary
                .strip_prefix('\'')?
                .split_once("': ")
                .map(|(name, _)| name.to_string())
        });

    let render_side = |side: RunSide, sha: &str, label: &str| -> String {
        let side_runs: Vec<&PairRun> = output.runs.iter().filter(|r| r.side == side).collect();
        let outcomes = if side_runs.is_empty() {
            "not run".to_string()
        } else {
            side_runs
                .iter()
                .map(|r| outcome_label(r.run.outcome))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let summary = match (first_of(side), &decisive_step) {
            (None, _) => "not run".to_string(),
            (Some(r), Some(step_name)) if r.run.outcome == Outcome::Pass => {
                match r.run.proofs.get(step_name) {
                    Some(detail) => format!("'{step_name}': {detail}"),
                    None => r.run.summary.clone(),
                }
            }
            (Some(r), _) => r.run.summary.clone(),
        };
        let formal_tag = first_of(side)
            .map(|r| format_formal_tag(r.run.formal.as_ref()))
            .unwrap_or_default();
        format!(
            "- {label} `{}`: {outcomes}.{formal_tag} {}",
            short_sha_display(sha),
            redact::one_line(&summary)
        )
    };

    format!(
        "**{} · {}** → `{}`\n{}{}\n{}\n- Evidence: `{}`\n",
        redact::one_line(&spec.id),
        redact::one_line(&spec.title),
        output.verdict.as_str(),
        forged_ip_card_line(spec),
        render_side(RunSide::Before, &output.before_sha, "Before"),
        render_side(RunSide::After, &output.after_sha, "After"),
        output.evidence_dir.display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
    use crate::spec::FormalMode;

    fn sample_spec(forged_ip: bool) -> ReproductionSpec {
        let header_line = if forged_ip {
            "    headers:\n      x-forwarded-for: \"192.0.2.1\"\n"
        } else {
            ""
        };
        let yaml = format!(
            r#"id: pair-sample
title: Sample bug reproduction
source: PR #123
requires:
  forge_origin_ip: {forged_ip}
steps:
  - type: http
    name: check scope
    service: api
    method: GET
    path: /items
{header_line}    expect:
      status: 404
"#
        );
        ReproductionSpec::parse_str(&yaml).unwrap()
    }

    fn make_run(
        side: RunSide,
        n: usize,
        outcome: Outcome,
        summary: &str,
        formal: Option<FormalSummary>,
    ) -> PairRun {
        PairRun {
            side,
            n,
            sha: "a".repeat(40),
            slot: 0,
            run: RunResult {
                spec_id: "pair-sample".into(),
                outcome,
                summary: summary.into(),
                evidence_dir: PathBuf::from("/ev/sub"),
                steps_dir: PathBuf::from("/ev/sub"),
                steps_file: PathBuf::from("/ev/sub/steps.jsonl"),
                duration_ms: 42,
                cause: None,
                phases: Default::default(),
                warning: None,
                reused_environment: false,
                proofs: BTreeMap::from([("check scope".to_string(), "status 404".to_string())]),
                forged_ip: false,
                formal,
                replay: None,
                interleave: None,
                formal_report: None,
                observations: Vec::new(),
                secrets: Vec::new(),
            },
        }
    }

    #[test]
    fn pair_verdict_matrix_and_exit_codes() {
        use Outcome::*;
        use PairVerdict as V;

        assert_eq!(V::from_outcomes(&[Fail, Fail], &[Pass, Pass]), V::Valid);
        assert_eq!(V::Valid.exit_code(), EXIT_OK);

        assert_eq!(
            V::from_outcomes(&[Pass, Pass], &[Pass, Pass]),
            V::DoesNotFailBefore
        );
        assert_eq!(V::DoesNotFailBefore.exit_code(), EXIT_FAIL);

        assert_eq!(
            V::from_outcomes(&[Fail, Fail], &[Fail, Fail]),
            V::DoesNotPassAfter
        );
        assert_eq!(V::DoesNotPassAfter.exit_code(), EXIT_FAIL);

        assert_eq!(V::from_outcomes(&[Fail, Pass], &[Pass, Pass]), V::Flaky);
        assert_eq!(V::from_outcomes(&[Fail, Fail], &[Pass, Fail]), V::Flaky);
        assert_eq!(V::from_outcomes(&[Pass, Fail], &[Fail, Fail]), V::Flaky);
        assert_eq!(V::Flaky.exit_code(), EXIT_FAIL);

        assert_eq!(
            V::from_outcomes(&[Fail, Inconclusive], &[Pass, Pass]),
            V::Inconclusive
        );
        assert_eq!(
            V::from_outcomes(&[Fail, Fail], &[Pass, Inconclusive]),
            V::Inconclusive
        );
        assert_eq!(V::from_outcomes(&[Fail], &[Pass, Pass]), V::Inconclusive);
        assert_eq!(V::from_outcomes(&[Fail, Fail], &[Pass]), V::Inconclusive);
        assert_eq!(V::from_outcomes(&[], &[Pass, Pass]), V::Inconclusive);
        assert_eq!(V::Inconclusive.exit_code(), EXIT_INCONCLUSIVE);
    }

    #[test]
    fn card_renders_decisive_step_forged_ip_formal_tag_and_redacts_jwt() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sigvalue";
        let spec = sample_spec(false);
        let output = PairOutput {
            spec_id: spec.id.clone(),
            title: spec.title.clone(),
            source: spec.source.clone(),
            before_sha: "a".repeat(40),
            after_sha: "b".repeat(40),
            verdict: PairVerdict::Valid,
            forged_ip: false,
            runs: vec![
                make_run(
                    RunSide::Before,
                    1,
                    Outcome::Fail,
                    &format!("'check scope': expected 404, got 200 ({jwt})"),
                    Some(FormalSummary {
                        status: FormalStatus::Invariant,
                        mode: FormalMode::Strict,
                        matched: 2,
                        observations: 3,
                        covered_actions: 1,
                        inferred_actions: 0,
                        simulated_actions: 0,
                        total_actions: 4,
                        report_path: PathBuf::from("/ev/before-1/formal.json"),
                    }),
                ),
                make_run(RunSide::Before, 2, Outcome::Fail, "same", None),
                make_run(
                    RunSide::After,
                    1,
                    Outcome::Pass,
                    "'other step': final step",
                    Some(FormalSummary {
                        status: FormalStatus::Conforms,
                        mode: FormalMode::Strict,
                        matched: 3,
                        observations: 3,
                        covered_actions: 2,
                        inferred_actions: 0,
                        simulated_actions: 0,
                        total_actions: 4,
                        report_path: PathBuf::from("/ev/after-1/formal.json"),
                    }),
                ),
                make_run(RunSide::After, 2, Outcome::Pass, "same", None),
            ],
            reserve_ms: 5,
            total_ms: 100,
            evidence_dir: PathBuf::from("/ev/pair-1"),
            card_path: PathBuf::from("/ev/pair-1/card.md"),
            replay: None,
        };

        let card = render_card(&spec, &output);
        assert_eq!(card.lines().count(), 4, "{card}");
        assert!(card.contains("→ `Valid`"), "{card}");
        assert!(card.contains("[TLA+: invariant 2/3]"), "{card}");
        assert!(card.contains("[TLA+: conforms 3/3]"), "{card}");
        assert!(
            card.contains(
                "`bbbbbbbbb`: Pass, Pass. [TLA+: conforms 3/3] 'check scope': status 404"
            ),
            "{card}"
        );
        assert!(!card.contains(jwt), "JWT leaked into card: {card}");
        assert!(card.contains("<redacted-jwt>"), "{card}");
        assert!(!card.contains("forged"), "{card}");

        let forged_spec = sample_spec(true);
        let forged_card = render_card(&forged_spec, &output);
        assert_eq!(forged_card.lines().count(), 5, "{forged_card}");
        assert_eq!(
            forged_card.lines().nth(1),
            Some(format!("- {FORGED_IP_NOTICE}").as_str()),
            "{forged_card}"
        );
    }

    #[test]
    fn unique_evidence_dirs_do_not_collide_within_same_second() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("pair-{}-same-spec", utc_timestamp());
        let dirs: Vec<PathBuf> = (0..3)
            .map(|_| create_unique_dir(dir.path(), &name).unwrap())
            .collect();
        assert!(dirs.iter().all(|d| d.is_dir()));
        assert_ne!(dirs[0], dirs[1]);
        assert_ne!(dirs[1], dirs[2]);
        assert_ne!(dirs[0], dirs[2]);
        assert!(dirs[1].ends_with(format!("{name}-2")));
        assert!(dirs[2].ends_with(format!("{name}-3")));
    }
}
