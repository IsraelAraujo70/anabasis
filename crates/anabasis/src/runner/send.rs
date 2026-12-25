//! The steps of a flow file that answers for a provider: a call that may stay in the middle, held
//! by what stands for the provider, and the answer that lets it go on.

use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Barrier};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::flow::look::Told;
use crate::spec::{ProviderStep, SendStep};

use super::http::{HttpResponse, prepare_failure_outcome, prepare_http_request, send_http};
use super::look::{fetch_all, shown_ask};
use super::pace::paced;
use super::{ExecCtx, StepOutcome};

const POLL: Duration = Duration::from_millis(10);
/// A call that neither ends nor asks a provider, next to one that is held, most likely waits for
/// that one (a lock): the scenario goes on after this long.
const BLOCKED: Duration = Duration::from_secs(2);
/// How long a response may still take when others came.
const ON_ITS_WAY: Duration = Duration::from_secs(1);
/// Without a call to tell the end of a run, the service has to look the same for this long.
const QUIET: Duration = Duration::from_millis(500);

type Answer = std::result::Result<HttpResponse, String>;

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
        Ok(r) => json!({ "status": r.status, "body": r.body_for_evidence() }),
        Err(e) => json!({ "error": e }),
    }
}

/// Sends the requests at the same moment. Each call ends with its response, or once a stand-in
/// holds what it asked.
pub(super) fn step_send(ctx: &mut ExecCtx<'_>, s: &SendStep) -> (StepOutcome, Value, Value, Value) {
    let none = Value::Null;
    ctx.target.request_sent();
    let mut prepared = Vec::new();
    for request in &s.requests {
        match prepare_http_request(ctx, request) {
            Ok(p) => prepared.push(p),
            Err((why, sent)) => {
                return (prepare_failure_outcome(ctx, why), sent, none.clone(), none);
            }
        }
    }
    let sent: Value = prepared.iter().map(|p| p.sent_evidence.clone()).collect();
    let before = held_ever(ctx);
    let mut waiting = Vec::new();
    let targets: Vec<(String, String)> = (prepared.iter())
        .map(|p| (p.target().0.to_string(), p.target().1.to_string()))
        .collect();
    let targets: Vec<(&str, &str)> = (targets.iter())
        .map(|(m, url)| (m.as_str(), url.as_str()))
        .collect();
    paced(ctx.config.http_rate_limit.as_ref(), &targets, || {
        let barrier = Arc::new(Barrier::new(prepared.len()));
        for (request, p) in prepared.into_iter().enumerate() {
            let (agent, barrier) = (ctx.agent.clone(), barrier.clone());
            let (tell, response) = channel();
            std::thread::spawn(move || {
                barrier.wait();
                let _ = tell.send(send_http(&agent, &p));
            });
            waiting.push(Pending {
                step: ctx.step,
                request,
                response,
            });
        }
    });

    let mut came: BTreeMap<usize, Answer> = BTreeMap::new();
    let started = Instant::now();
    let mut last_news = started;
    let mut held = 0;
    let blocked = loop {
        let known = came.len() + held;
        waiting.retain(|p| match p.poll() {
            Some(answer) => {
                came.insert(p.request, answer);
                false
            }
            None => true,
        });
        held = held_ever(ctx) - before;
        if came.len() + held != known {
            last_news = Instant::now();
        }
        if waiting.is_empty() {
            break 0;
        }
        if held >= waiting.len() {
            // What a worker of the service asked is held too, and then a response may be on its
            // way.
            let enough = if came.is_empty() {
                POLL * 5
            } else {
                ON_ITS_WAY
            };
            if last_news.elapsed() >= enough {
                break 0;
            }
        }
        if held > 0 && held < waiting.len() && last_news.elapsed() >= BLOCKED {
            break waiting.len() - held;
        }
        if started.elapsed() >= s.within {
            let why = format!(
                "in {} s the service neither answered nor asked a provider that stands in the test",
                s.within.as_secs()
            );
            return (StepOutcome::Mismatch(why), sent, none.clone(), none);
        }
        sleep(POLL);
    };

    let of = |k: usize| came.get(&k);
    ctx.calls = (0..s.requests.len())
        .map(|k| match of(k) {
            Some(Ok(r)) => Told::Status(r.status),
            _ if blocked == 0 => Told::Held,
            _ => Told::Nothing,
        })
        .collect();
    let received = (0..s.requests.len())
        .map(|k| of(k).map_or(json!({ "waits": true }), response_of))
        .collect();
    ctx.pending.append(&mut waiting);
    if let Some(Err(why)) = came.values().find(|a| a.is_err()) {
        return (StepOutcome::Error(why.clone()), sent, received, none);
    }
    let detail = match (came.len(), held, blocked) {
        (n, 0, _) => format!("{n} answered"),
        (n, held, 0) => format!("{n} answered, {held} held at a provider"),
        (n, held, blocked) => format!(
            "{n} answered, {held} held at a provider, and {blocked} most likely waiting for that"
        ),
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

    let before = held_ever(ctx);
    let mut received = match stand_in.answer(word) {
        Some(Ok(given)) => given,
        Some(Err(why)) => return (StepOutcome::SpecError(why), sent, none.clone(), none),
        None => {
            let why = "the call went away before its answer".to_string();
            return (StepOutcome::Error(why), sent, none.clone(), none);
        }
    };
    let (responses, end) = go_on(ctx, s, before);
    let lost = (responses.as_array().into_iter().flatten())
        .find_map(|r| r["error"].as_str())
        .map(|why| format!("a call was lost once '{}' had answered: {why}", s.provider));
    received["responses"] = responses;
    if let Some(why) = lost {
        return (StepOutcome::Error(why), sent, received, none);
    }
    let detail = format!("'{}' answered '{word}'; {end}", s.provider);
    (StepOutcome::Match(detail), sent, received, none)
}

/// Waits until the run that got its answer is at its next wait or at its end: its call is
/// answered, or a stand-in holds another one. When no call of the test is open, nobody outside
/// sees that end, and what tells it is a service that stopped changing.
fn go_on(ctx: &mut ExecCtx<'_>, s: &ProviderStep, before: usize) -> (Value, String) {
    let started = Instant::now();
    let mut responses = Vec::new();
    while !ctx.pending.is_empty() && started.elapsed() < s.within {
        responses.extend(take_responses(ctx));
        if !responses.is_empty() {
            // One that waited for this one may end right after it.
            sleep(POLL * 5);
            responses.extend(take_responses(ctx));
            let end = format!("{} call(s) of the test ended", responses.len());
            return (Value::Array(responses), end);
        }
        if held_ever(ctx) > before {
            return (Value::Array(responses), "the service asked again".into());
        }
        sleep(POLL);
    }
    let asks = s.look.asks();
    let mut last: Option<(Vec<Value>, Instant)> = None;
    let started = Instant::now();
    loop {
        if held_ever(ctx) > before {
            return (Value::Array(responses), "the service asked again".into());
        }
        let now: Vec<Value> = match fetch_all(ctx, &s.look, &asks) {
            Ok(came) => (came.iter())
                .map(|(ask, came)| json!([shown_ask(ask), format!("{came:?}")]))
                .collect(),
            Err(_) => Vec::new(),
        };
        match &last {
            Some((before, since)) if *before == now => {
                if since.elapsed() >= QUIET {
                    let end = "no call of the test was open to tell its end, so it is taken from a \
                               service that stopped changing";
                    return (Value::Array(responses), end.into());
                }
            }
            _ => last = Some((now, Instant::now())),
        }
        if started.elapsed() >= s.within {
            return (
                Value::Array(responses),
                "the service goes on changing".into(),
            );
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
