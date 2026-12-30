//! Walks that gave no answer: why, what to do about them, and how many the caller accepts.

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::cause::Cause;
use crate::formal::LIMIT_ADVICE;
use crate::redact;
use crate::runner::{Outcome, RunResult};

/// Longest reason kept: the one of a limit says how far the checker searched.
const MAX_REASON_CHARS: usize = 600;

/// How many walks may go without an answer and the result still be green (`--allow-unanswered`).
/// None by default.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(into = "String", try_from = "String")]
pub enum AllowUnanswered {
    Walks(usize),
    /// Of the walks made, `0.0..=100.0`.
    Percent(f64),
}

impl Default for AllowUnanswered {
    fn default() -> Self {
        Self::Walks(0)
    }
}

impl From<AllowUnanswered> for String {
    fn from(allowed: AllowUnanswered) -> Self {
        allowed.to_string()
    }
}

impl TryFrom<String> for AllowUnanswered {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        text.parse()
    }
}

impl AllowUnanswered {
    pub(super) fn is_none(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn accepts(self, unanswered: usize, walks: usize) -> bool {
        match self {
            Self::Walks(most) => unanswered <= most,
            Self::Percent(most) => unanswered as f64 * 100.0 <= most * walks as f64,
        }
    }
}

impl FromStr for AllowUnanswered {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        let parsed = match text.strip_suffix('%') {
            Some(percent) => percent
                .parse()
                .ok()
                .filter(|p: &f64| (0.0..=100.0).contains(p) && p.is_sign_positive())
                .map(Self::Percent),
            None => text.parse().ok().map(Self::Walks),
        };
        match parsed {
            Some(allowed) => Ok(allowed),
            None => bail!("expected a number of walks (2) or a share of them (5%), got '{text}'"),
        }
    }
}

impl fmt::Display for AllowUnanswered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Walks(n) => write!(f, "{n}"),
            Self::Percent(p) => write!(f, "{p}%"),
        }
    }
}

/// The walks that gave no answer for one cause.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnansweredWalks {
    pub cause: Cause,
    pub walks: usize,
    /// What the first of them said.
    pub reason: String,
    /// What to do about it.
    pub next: String,
    /// The evidence of the first of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

impl UnansweredWalks {
    pub(super) fn redacted(&self) -> Self {
        Self {
            cause: self.cause,
            walks: self.walks,
            reason: redact::text(&redact::marked(&self.reason, MAX_REASON_CHARS), &[]),
            next: self.next.clone(),
            evidence: self.evidence.as_deref().map(|e| redact::text(e, &[])),
        }
    }
}

/// Walks made a second time because the environment failed under the first.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepeatedWalks {
    pub walks: usize,
    /// How many of them had an answer the second time.
    pub answered: usize,
    /// Why the first was repeated.
    pub reason: String,
}

impl RepeatedWalks {
    pub(super) fn redacted(&self) -> Self {
        Self {
            reason: redact::text(&redact::marked(&self.reason, MAX_REASON_CHARS), &[]),
            ..self.clone()
        }
    }
}

/// Why `run` says nothing about the service, if that is so.
pub(super) fn no_answer(run: &Result<RunResult>) -> Option<(Cause, String)> {
    match run {
        Ok(result) if result.outcome != Outcome::Inconclusive => None,
        Ok(result) => {
            let cause = result.cause.unwrap_or(Cause::Environment);
            Some((cause, result.summary.clone()))
        }
        Err(err) => Some((Cause::of_error(err), format!("{err:#}"))),
    }
}

/// Counts a walk without an answer, under its cause.
pub(super) fn count(
    unanswered: &mut Vec<UnansweredWalks>,
    cause: Cause,
    reason: String,
    evidence: Option<&Path>,
) {
    if let Some(known) = unanswered.iter_mut().find(|u| u.cause == cause) {
        known.walks += 1;
        return;
    }
    let next = match cause {
        Cause::Limit => LIMIT_ADVICE,
        Cause::Environment => {
            "The service, its database or something else it needs did not come up or did not answer in time: see its logs in the evidence, fix that, and run again with the same --seed."
        }
        Cause::Product => {
            "The service went down, failed to answer a setup request, or failed only in a reused environment. This may be a bug, so --allow-unanswered never accepts it: see the evidence."
        }
        Cause::Spec => {
            "The action map, the model or the configuration does not let the walk be judged: fix what the reason says."
        }
    };
    unanswered.push(UnansweredWalks {
        cause,
        walks: 1,
        reason,
        next: next.to_string(),
        evidence: evidence.map(|dir| dir.display().to_string()),
    });
}
