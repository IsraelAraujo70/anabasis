//! The steps of a flow file that answers for a provider: a call that may stay in the middle, held
//! by what stands for the provider, and the answer that lets it go on.

use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Barrier};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::cause::Cause;
use crate::flow::look::Told;
use crate::lifecycle::run_command_with_timeout;
use crate::redact::{MAX_SHOWN, marked};
use crate::spec::{Act, ProviderStep, SendStep, default_exec_inherit_env};

use super::data::write_sql;
use super::exec::build_isolated_program;
use super::http::{
    HttpResponse, PreparedRequest, prepare_failure_outcome, prepare_http_request, send_http,
};
use super::look::{fetch_all, shown_ask};
use super::pace::wait_for_room;
use super::template::interpolate_runtime;
use super::{ExecCtx, StepOutcome};

const POLL: Duration = Duration::from_millis(10);
/// A call that neither ends nor asks a provider, next to one that is held, most likely waits for
/// that one (a lock): the scenario goes on after this long.
const BLOCKED: Duration = Duration::from_secs(2);
/// How long a response may still take when others came.
const ON_ITS_WAY: Duration = Duration::from_secs(1);
/// Without a call to tell the end of a run, the service has to look the same for this long.
const QUIET: Duration = Duration::from_millis(500);

/// What an act ended with.
enum End {
    Answered(HttpResponse),
    /// Something that is not a request, and what it says of itself.
    Done(Value),
    /// It could not be done, which says nothing of the service.
    Failed(String),
}

type Answer = std::result::Result<End, String>;

/// An act that is ready to be done.
enum Ready {
    Request(PreparedRequest),
    Sql {
        url: Option<String>,
        query: String,
        given: Vec<String>,
    },
    Command(std::process::Command),
}

/// More than what it does may take, so that its own limit is what ends it.
const GRACE: Duration = Duration::from_secs(3);

impl Ready {
    fn act(self, agent: &ureq::Agent, within: Duration) -> Answer {
        Ok(match self {
            Ready::Request(p) => End::Answered(send_http(agent, &p)?),
            Ready::Sql { url, query, given } => {
                match write_sql(url.as_deref(), &query, &given, within) {
                    Ok(rows) => End::Done(json!({ "rows": rows })),
                    Err(e) if Cause::of_error(&e) == Cause::Spec => {
                        End::Failed(format!("the SQL failed: {e:#}"))
                    }
                    Err(e) => return Err(format!("the SQL failed: {e:#}")),
                }
            }
            Ready::Command(command) => match run_command_with_timeout(command, Some(within)) {
                Ok(out) if out.status.success() => {
                    let text = String::from_utf8_lossy(&out.stdout);
                    End::Done(json!({ "stdout": marked(text.trim(), MAX_SHOWN) }))
                }
                Ok(out) => {
                    let text = String::from_utf8_lossy(&out.stderr);
                    let text = marked(text.trim(), MAX_SHOWN);
                    End::Failed(format!("the command ended with {}: {text}", out.status))
                }
                Err(e) => End::Failed(format!("the command failed: {e:#}")),
            },
        })
    }
}

/// A call that has no response yet.
pub(crate) struct Pending {
    /// The step that sent it, and which of its requests it is, from 0.
    step: usize,
    request: usize,
    response: Receiver<Answer>,
}

impl Pending {
    fn poll(&self) -> Option<Answer> {
        match self.response.try_recv() {
            Ok(answer) => Some(answer),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("the call ended without an answer".into())),
        }
    }
}

fn held_ever(ctx: &ExecCtx<'_>) -> usize {
    ctx.target.stand_ins.values().map(|s| s.held_ever()).sum()
}

fn response_of(answer: &Answer) -> Value {
    match answer {
        Ok(End::Answered(r)) => json!({ "status": r.status, "body": r.body_for_evidence() }),
        Ok(End::Done(what)) => json!({ "done": what }),
        Ok(End::Failed(why)) => json!({ "error": why }),
        Err(e) => json!({ "error": e }),
    }
}

/// Does all of it at the same moment. Each call ends with its response, or once a stand-in
/// holds what it asked.
pub(super) fn step_send(ctx: &mut ExecCtx<'_>, s: &SendStep) -> (StepOutcome, Value, Value, Value) {
    let none = Value::Null;
    ctx.target.request_sent();
    let mut prepared = Vec::new();
    let mut shown: Vec<Value> = Vec::new();
    for act in &s.acts {
        let request = match act {
            Act::Request(request) => request,
            Act::Sql { query, given } => {
                shown.push(json!({ "sql": query, "with": given }));
                prepared.push(Ready::Sql {
                    url: ctx.target.database_url.clone(),
                    query: query.clone(),
                    given: given.clone(),
                });
                continue;
            }
            Act::Command { all, id } => {
                let templates = &ctx.target.runtime_templates;
                let all = all.iter().map(|a| {
                    // What is in an id is not a template.
                    let parts = a.split("{id}");
                    let parts = parts.map(|p| interpolate_runtime(p, &ctx.vars, templates));
                    let parts = parts.collect::<anyhow::Result<Vec<_>>>()?;
                    Ok(parts.join(id.as_deref().unwrap_or("{id}")))
                });
                let all: Vec<String> = match all.collect::<anyhow::Result<_>>() {
                    Ok(all) => all,
                    Err(e) => {
                        let why = StepOutcome::SpecError(format!("command: {e:#}"));
                        return (why, none.clone(), none.clone(), none);
                    }
                };
                shown.push(json!({ "command": all }));
                prepared.push(Ready::Command(build_isolated_program(
                    &all[0],
                    &all[1..],
                    &ctx.target.root_dir,
                    &default_exec_inherit_env(),
                    &BTreeMap::new(),
                    &ctx.config.env_guard,
                )));
                continue;
            }
        };
        match prepare_http_request(ctx, request) {
            Ok(p) => {
                shown.push(p.sent_evidence.clone());
                prepared.push(Ready::Request(p));
            }
            Err((why, sent)) => {
                return (prepare_failure_outcome(ctx, why), sent, none.clone(), none);
            }
        }
    }
    let sent = Value::Array(shown);
    let mut waiting = Vec::new();
    let targets: Vec<(String, String)> = (prepared.iter())
        .filter_map(|p| match p {
            Ready::Request(p) => Some((p.target().0.to_string(), p.target().1.to_string())),
            _ => None,
        })
        .collect();
    let targets: Vec<(&str, &str)> = (targets.iter())
        .map(|(m, url)| (m.as_str(), url.as_str()))
        .collect();
    let on_its_way = wait_for_room(ctx.config.http_rate_limit.as_ref(), &targets);
    // After the wait, in which a call of a step before may have asked.
    let before = held_ever(ctx);
    let barrier = Arc::new(Barrier::new(prepared.len()));
    for (request, p) in prepared.into_iter().enumerate() {
        let (agent, barrier) = (ctx.agent.clone(), barrier.clone());
        let (tell, response) = channel();
        let within = s.within;
        std::thread::spawn(move || {
            barrier.wait();
            let _ = tell.send(p.act(&agent, within));
        });
        waiting.push(Pending {
            step: ctx.step,
            request,
            response,
        });
    }

    let mut came: BTreeMap<usize, Answer> = BTreeMap::new();
    let started = Instant::now();
    let mut last_news = started;
    // When the last request was answered, or known to be held.
    let mut counted = started;
    let mut held = 0;
    let accepted = |came: &BTreeMap<usize, Answer>| {
        let ok = |a: &&Answer| match a {
            Ok(End::Answered(r)) => r.status < 400,
            Ok(End::Done(_)) => true,
            _ => false,
        };
        came.values().filter(ok).count()
    };
    let blocked = loop {
        let known = came.len() + held;
        waiting.retain(|p| match p.poll() {
            Some(answer) => {
                if matches!(s.acts[p.request], Act::Request(_)) {
                    counted = Instant::now();
                }
                came.insert(p.request, answer);
                false
            }
            None => true,
        });
        let now_held = held_ever(ctx) - before;
        if now_held != held {
            counted = Instant::now();
        }
        held = now_held;
        if came.len() + held != known {
            last_news = Instant::now();
        }
        if waiting.is_empty() {
            break 0;
        }
        // The run of a call that was accepted may be the one that asked.
        if held >= accepted(&came) + waiting.len() {
            let enough = match came.is_empty() && !ctx.runs_on {
                true => POLL * 5,
                // A response may be on its way.
                false => ON_ITS_WAY,
            };
            if last_news.elapsed() >= enough {
                break 0;
            }
        } else if held > 0 && last_news.elapsed() >= BLOCKED {
            break waiting.len();
        }
        let only_requests = s.requests().count() == s.acts.len();
        let limit = match only_requests {
            true => s.within,
            false => s.within + GRACE,
        };
        if started.elapsed() >= limit {
            let lost = came.values().find_map(|a| match a {
                Err(why) | Ok(End::Failed(why)) => Some(why.clone()),
                Ok(_) => None,
            });
            // What did not end is not the service, or not only.
            let of_ours = (waiting.iter()).any(|p| !matches!(s.acts[p.request], Act::Request(_)));
            let lost = lost.or(of_ours.then(|| {
                let s = s.within.as_secs();
                format!("a `sql` or a `command` did not end in {s} s")
            }));
            let received = (0..s.acts.len())
                .map(|k| came.get(&k).map_or(json!({ "waits": true }), response_of))
                .collect();
            if let Some(why) = lost {
                return (StepOutcome::Error(why), sent, received, none);
            }
            let why = format!(
                "in {} s the service neither answered nor asked a provider that stands in the test",
                s.within.as_secs()
            );
            return (StepOutcome::Mismatch(why), sent, received, none);
        }
        sleep(POLL);
    };

    match blocked {
        0 => on_its_way.counted_by(counted),
        // Nobody sees how far the others got.
        _ => drop(on_its_way),
    }
    let took = accepted(&came);
    ctx.asked = match blocked {
        0 => 0,
        waiting => held.saturating_sub(took).min(waiting),
    };
    ctx.runs_on |= took > 0;
    let of = |k: usize| came.get(&k);
    ctx.calls = (0..s.acts.len())
        .map(|k| match of(k) {
            Some(Ok(End::Answered(r))) => Told::Status(r.status),
            Some(Ok(_)) => Told::Done,
            _ if blocked == 0 => Told::Held,
            _ => Told::Nothing,
        })
        .collect();
    let received = (0..s.acts.len())
        .map(|k| of(k).map_or(json!({ "waits": true }), response_of))
        .collect();
    ctx.pending.append(&mut waiting);
    for answer in came.values() {
        let outcome = match answer {
            Err(why) => StepOutcome::Error(why.clone()),
            Ok(End::Failed(why)) => StepOutcome::SpecError(why.clone()),
            Ok(_) => continue,
        };
        return (outcome, sent, received, none);
    }
    let detail = match (came.len(), held, blocked) {
        (n, 0, _) => format!("{n} answered"),
        (n, held, 0) => format!("{n} answered, {held} held at a provider"),
        (n, held, blocked) => {
            format!("{n} answered, {blocked} did not, and a provider was asked {held} time(s)")
        }
    };
    (StepOutcome::Match(detail), sent, received, none)
}

/// `await bank.called()` and `await bank.answers('paid')`.
pub(super) fn step_provider(
    ctx: &mut ExecCtx<'_>,
    s: &ProviderStep,
) -> (StepOutcome, Value, Value, Value) {
    let none = Value::Null;
    let sent = json!({ "provider": s.provider, "answer": s.answer });
    let Some(stand_in) = ctx.target.stand_ins.get(&s.provider).cloned() else {
        let why = format!("nothing stands for '{}'", s.provider);
        return (StepOutcome::Error(why), sent, none.clone(), none);
    };
    let started = Instant::now();
    let call = loop {
        if let Some(call) = stand_in.waiting() {
            break call;
        }
        if started.elapsed() >= s.within {
            let why = format!(
                "in {} s the service did not call '{}'",
                s.within.as_secs(),
                s.provider
            );
            return (StepOutcome::Mismatch(why), sent, none.clone(), none);
        }
        sleep(POLL);
    };
    let Some(word) = &s.answer else {
        let detail = format!("the service called '{}'", s.provider);
        let received = json!({ "call": call });
        return (StepOutcome::Match(detail), sent, received, none);
    };

    // What ended before this answer does not tell the end of the run that gets it.
    let mut early = take_responses(ctx);
    let open = ctx.pending.len();
    let alone = open == 1 && early.is_empty() && !ctx.runs_on;
    let before = held_ever(ctx);
    let mut received = match stand_in.answer(word) {
        Some(Ok(given)) => given,
        Some(Err(why)) => return (StepOutcome::SpecError(why), sent, none.clone(), none),
        None => {
            let why = "the call went away before its answer".to_string();
            return (StepOutcome::Error(why), sent, none.clone(), none);
        }
    };
    let end = go_on(ctx, s, before, alone, &mut early);
    let lost = (early.iter())
        .find_map(|r| r["error"].as_str())
        .map(|why| format!("a call was lost once '{}' had answered: {why}", s.provider));
    received["responses"] = early.into();
    if let Some(why) = lost {
        return (StepOutcome::Error(why), sent, received, none);
    }
    let end = match end {
        Ok(end) => end,
        Err(why) => return (StepOutcome::Mismatch(why), sent, received, none),
    };
    let detail = format!("'{}' answered '{word}'; {end}", s.provider);
    (StepOutcome::Match(detail), sent, received, none)
}

/// Waits until the run that got its answer is at its next wait or at its end: its call is
/// answered, or a stand-in holds another one. `alone` says that the only open call is of that run.
/// When it is not, nobody outside sees that end for sure, and the service also has to stop
/// changing.
fn go_on(
    ctx: &mut ExecCtx<'_>,
    s: &ProviderStep,
    before: usize,
    alone: bool,
    responses: &mut Vec<Value>,
) -> std::result::Result<String, String> {
    let started = Instant::now();
    let asked_again = || Ok("the service asked again".to_string());
    let had = responses.len();
    let held =
        |ctx: &ExecCtx<'_>| -> usize { ctx.target.stand_ins.values().map(|s| s.held_now()).sum() };
    // A call that is still held waits for an answer that comes later, and not for this one.
    while held(ctx) < ctx.pending.len() && responses.len() == had {
        responses.extend(take_responses(ctx));
        if held_ever(ctx) > before {
            return asked_again();
        }
        if started.elapsed() >= s.within {
            return Err(format!(
                "in {} s after the answer of '{}' the service neither answered the call nor asked \
                 again",
                s.within.as_secs(),
                s.provider
            ));
        }
        sleep(POLL);
    }
    if alone && ctx.pending.is_empty() {
        return Ok("the call of the test ended".into());
    }
    let Some(look) = s.look.get::<crate::flow::look::Look>() else {
        return Err("the step does not hold the look of a flow file".into());
    };
    let asks = look.asks(ctx.config.database_kind());
    let mut last: Option<(Vec<Value>, Instant)> = None;
    let started = Instant::now();
    loop {
        if held_ever(ctx) > before {
            return asked_again();
        }
        let came = take_responses(ctx);
        let news = !came.is_empty();
        responses.extend(came);
        let now: Vec<Value> = match fetch_all(ctx, look, &asks) {
            Ok(came) => (came.iter())
                .map(|(ask, came)| json!([shown_ask(ask), format!("{came:?}")]))
                .collect(),
            Err(_) => Vec::new(),
        };
        match &last {
            Some((before, since)) if *before == now && !news => {
                // Another call that is still open most likely ends now, unless it is held.
                let enough = match held(ctx) >= ctx.pending.len() {
                    true => QUIET,
                    false => BLOCKED,
                };
                if since.elapsed() >= enough {
                    return Ok("the service stopped changing".into());
                }
            }
            _ => last = Some((now, Instant::now())),
        }
        if started.elapsed() >= s.within {
            return Ok("the service goes on changing".into());
        }
        sleep(POLL * 5);
    }
}

/// The responses that came since the last time, each with the call that it is of.
fn take_responses(ctx: &mut ExecCtx<'_>) -> Vec<Value> {
    let mut out = Vec::new();
    ctx.pending.retain(|p| match p.poll() {
        Some(answer) => {
            let mut response = response_of(&answer);
            response["step"] = p.step.into();
            response["request"] = p.request.into();
            out.push(response);
            false
        }
        None => true,
    });
    out
}
