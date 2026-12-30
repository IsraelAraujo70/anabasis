//! The `look` step of a flow file: asks the service for the fields that the file says how to
//! read, and holds them to an `expect`, an `until` and every `never`.

use std::collections::BTreeMap;
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::cause::Cause;
use crate::flow::look::{Ask, Asks, Came, Look, Seen, Verdict};
use crate::spec::{HttpMethod, HttpRequest, LookStep};

use super::data::{query_sql_each, query_sql_json_with};
use super::http::{prepare_failure_outcome, prepare_http_request, send_http};
use super::pace::paced;
use super::{ExecCtx, StepOutcome};

/// Between two looks of an `until`.
const AGAIN_AFTER: Duration = Duration::from_millis(200);

pub(super) fn step_look(
    ctx: &mut ExecCtx<'_>,
    step: &LookStep,
) -> (StepOutcome, Value, Value, Value) {
    let Some(look) = step.look.get::<Look>() else {
        let why = "the step does not hold the look of a flow file".to_string();
        return (
            StepOutcome::SpecError(why),
            Value::Null,
            Value::Null,
            Value::Null,
        );
    };
    let asks = look.asks(ctx.config.database_kind());
    let started = Instant::now();
    let mut looks = 0u32;
    let mut still_held = Vec::new();
    let (outcome, seen) = loop {
        looks += 1;
        let found = see(ctx, look, &asks);
        let Asks::Until { within, .. } = look.asks else {
            break match found {
                Ok(seen) => (judge(ctx, look, &seen), Some(seen)),
                Err(outcome) => (outcome, None),
            };
        };
        let here = match &found {
            Ok(seen) => seen.claim.as_ref().map(|c| c.verdict),
            Err(_) => None,
        };
        let over = started.elapsed() >= within;
        // What must never happen was seen, though it may be gone by the next look.
        let broken = found.as_ref().ok().and_then(|seen| look.broken(seen));
        match found {
            Ok(seen) if broken.is_some() => {
                break (
                    StepOutcome::Mismatch(broken.unwrap_or_default()),
                    Some(seen),
                );
            }
            Ok(seen) if here == Some(Verdict::Broken) && over => {
                still_held = held_calls(ctx);
                let detail = format!(
                    "it did not come true in {} s: {}",
                    within.as_secs(),
                    look.shown(&seen, seen.claim.as_ref())
                );
                break (StepOutcome::Mismatch(detail), Some(seen));
            }
            Ok(seen) if here != Some(Verdict::Broken) => {
                break (judge(ctx, look, &seen), Some(seen));
            }
            Err(outcome) if over || matches!(outcome, StepOutcome::SpecError(_)) => {
                break (outcome, None);
            }
            _ => sleep(AGAIN_AFTER.min(within.saturating_sub(started.elapsed()))),
        }
    };
    let sent = json!({
        "asked": asks.iter().map(shown_ask).collect::<Vec<_>>(),
        "looks": looks,
    });
    let mut received = json!({ "seen": seen });
    if let Asks::Answers { design, .. } = &look.asks {
        received["answers"] = json!({ "design": design, "service": ctx.calls });
    }
    if !still_held.is_empty() {
        received["still_held"] = json!(still_held);
    }
    (outcome, sent, received, Value::Null)
}

/// The oldest call that each stand-in still holds.
fn held_calls(ctx: &ExecCtx<'_>) -> Vec<Value> {
    (ctx.target.stand_ins.iter())
        .filter_map(|(name, s)| Some(json!({ "provider": name, "call": s.waiting()? })))
        .collect()
}

pub(super) fn shown_ask(ask: &Ask) -> String {
    match ask {
        Ask::Route { path, persona, .. } => match persona {
            Some(who) => format!("GET {path} as {who}"),
            None => format!("GET {path}"),
        },
        Ask::StandIn(name) => format!("the counts of the stand-in '{name}'"),
        Ask::Tables { query, ids } if ids.is_empty() => query.clone(),
        Ask::Tables { query, ids } => format!("{query}\n-- with {ids:?}"),
        Ask::Selects(all) => (all.iter())
            .map(|s| match s.ids.is_empty() {
                true => s.query.clone(),
                false => format!("{} -- with {:?}", s.query, s.ids),
            })
            .collect::<Vec<_>>()
            .join(";\n"),
    }
}

fn judge(ctx: &ExecCtx<'_>, look: &Look, seen: &Seen) -> StepOutcome {
    match look.wrong(seen, &ctx.calls, ctx.asked) {
        Err(why) if look.asks == Asks::Start => StepOutcome::SpecError(why),
        Err(why) => StepOutcome::Mismatch(why),
        Ok(what) => StepOutcome::Match(what),
    }
}

/// One picture of the service. What seems wrong in a picture of more than one place, which are
/// not of the same moment, is looked at once more.
fn see(ctx: &mut ExecCtx<'_>, look: &Look, asks: &[Ask]) -> std::result::Result<Seen, StepOutcome> {
    let mut once = || {
        let came = fetch_all(ctx, look, asks)?;
        let picture = look.picture(&came);
        let picture = picture.map_err(|why| StepOutcome::SpecError(why.0))?;
        Ok((look.see(&picture, &ctx.pictures), picture))
    };
    let (mut seen, mut picture) = once()?;
    if look.is_torn(&seen) {
        sleep(AGAIN_AFTER);
        (seen, picture) = once()?;
    }
    if ctx.pictures.last() != Some(&picture) {
        ctx.pictures.push(picture);
    }
    Ok(seen)
}

pub(super) fn fetch_all(
    ctx: &mut ExecCtx<'_>,
    look: &Look,
    asks: &[Ask],
) -> std::result::Result<BTreeMap<Ask, Came>, StepOutcome> {
    let each = asks.iter();
    each.map(|ask| Ok((ask.clone(), fetch(ctx, look, ask)?)))
        .collect()
}

fn of_tables(came: anyhow::Result<Value>) -> std::result::Result<Came, StepOutcome> {
    came.map(Came::Body).map_err(|e| {
        let detail = format!("reading the tables: {e:#}");
        match Cause::of_error(&e) {
            Cause::Spec => StepOutcome::SpecError(detail),
            _ => StepOutcome::Error(detail),
        }
    })
}

fn fetch(ctx: &mut ExecCtx<'_>, look: &Look, ask: &Ask) -> std::result::Result<Came, StepOutcome> {
    match ask {
        Ask::StandIn(name) => match ctx.target.stand_ins.get(name) {
            Some(stand_in) => Ok(Came::Body(stand_in.counts())),
            None => Err(StepOutcome::SpecError(format!(
                "'{name}' is a program of your own, and `run` cannot ask what it counted"
            ))),
        },
        Ask::Tables { query, ids } => of_tables(query_sql_json_with(
            ctx.target.database_url.as_deref(),
            query,
            ids,
        )),
        Ask::Selects(all) => of_tables(query_sql_each(ctx.target.database_url.as_deref(), all)),
        Ask::Route {
            path,
            persona,
            headers,
        } => {
            let request = HttpRequest {
                service: look.service(),
                provider: None,
                method: HttpMethod::Get,
                path: path.clone(),
                persona: persona.clone(),
                headers: headers.iter().cloned().collect(),
                body: None,
                body_text: None,
                multipart: None,
                basic: None,
            };
            let prepared = match prepare_http_request(ctx, &request) {
                Ok(p) => p,
                Err((why, _)) => return Err(prepare_failure_outcome(ctx, why)),
            };
            ctx.target.request_sent();
            let limit = ctx.config.http_rate_limit.as_ref();
            let came = paced(limit, &[prepared.target()], || {
                send_http(&ctx.agent, &prepared)
            })
            .map_err(StepOutcome::Error)?;
            match came.status {
                200..300 if came.is_json => Ok(Came::Body(came.body)),
                200..300 => Err(StepOutcome::SpecError(format!(
                    "GET {path} did not answer JSON, so no field can be read there"
                ))),
                404 if look.is_of_a_row(path) => Ok(Came::NoRow),
                500.. => Err(StepOutcome::ServerError(format!(
                    "GET {path} answered {}, so nothing could be read there",
                    came.status
                ))),
                status => Err(StepOutcome::SpecError(format!(
                    "GET {path} answered {status}, so nothing could be read there. Check the path, \
                     and who asks: `GET('{path}', {{ as: '...' }})`"
                ))),
            }
        }
    }
}
