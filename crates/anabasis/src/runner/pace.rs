//! Client side of a service's rate limit (`http_rate_limit`): a request waits only when the route it
//! goes to already took as many as the service accepts, so a run is as fast as the limit lets it be.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{LazyLock, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::cause::{RateLimitWaits, millis};
use crate::config::{HttpRateLimit, ProjectConfig};
use crate::redis::RedisEndpoint;

/// The service counts in whole milliseconds of its own clock.
const MARGIN: Duration = Duration::from_millis(5);

/// When the requests of each route were answered. It outlives a run, because a service kept for the
/// next one (`lifecycle.reuse_environment`) still counts them; its port tells it from the others.
static ANSWERED: LazyLock<Mutex<HashMap<String, Vec<Instant>>>> = LazyLock::new(Mutex::default);

/// The names that had a count of the limit to delete, with the Redis they are in. From then on it is
/// known that the services count there, so when nothing is left to delete nothing is counted.
static FOUND: LazyLock<Mutex<HashSet<(SocketAddr, String)>>> = LazyLock::new(Mutex::default);

/// `GET http://127.0.0.1:18080 2` for `/orders/42`. Which part of a path is an id cannot be told from
/// the path (`/orders/not-a-uuid`), so all the paths with as many segments count as one route: some
/// requests wait for the limit of another route, and none goes over its own.
fn route(method: &str, url: &str) -> String {
    let url = url.split(['?', '#']).next().unwrap_or(url);
    let path_at = url.find("://").and_then(|at| {
        let host = at + 3;
        url[host..].find('/').map(|slash| host + slash)
    });
    let (origin, path) = url.split_at(path_at.unwrap_or(url.len()));
    let segments = path.split('/').filter(|part| !part.is_empty()).count();
    format!("{method} {origin} {segments}")
}

/// How long until the route that answered at `answered` takes `burst` more requests at once. A burst
/// above the limit waits for a window with nothing in it, to find the service as a first one does.
fn wait_for(answered: &[Instant], burst: usize, limit: &HttpRateLimit, now: Instant) -> Duration {
    let keep = (limit.max as usize).saturating_sub(burst);
    // The newest one that has to leave the window.
    let Some(leaves) = answered.len().checked_sub(keep + 1) else {
        return Duration::ZERO;
    };
    let window = Duration::from_millis(limit.per_ms) + MARGIN;
    (answered[leaves] + window).saturating_duration_since(now)
}

/// Keeps the requests of one run to the limit of its services.
pub(super) struct Pacing<'a> {
    limit: Option<&'a HttpRateLimit>,
    /// The keys of `http_rate_limit.clear` and the Redis they are in.
    clear: Option<(&'a str, &'a RedisEndpoint)>,
    did: Mutex<Did>,
}

#[derive(Default)]
struct Did {
    waits: RateLimitWaits,
    /// Why the last wait was not cleared.
    why_not: Option<String>,
}

impl<'a> Pacing<'a> {
    /// `redis` is where the services count. Without it every wait is slept, as without `clear`.
    pub(super) fn new(config: &'a ProjectConfig, redis: Option<&'a RedisEndpoint>) -> Self {
        let limit = config.http_rate_limit.as_ref();
        let keys = limit.and_then(|l| l.clear.as_ref());
        Self {
            limit,
            clear: keys.map(|c| c.redis.as_str()).zip(redis),
            did: Mutex::default(),
        }
    }

    pub(super) fn waits(&self) -> RateLimitWaits {
        self.did.lock().unwrap_or_else(|e| e.into_inner()).waits
    }

    /// What to say of a run that waited and never had anything to delete: the pattern may be wrong.
    pub(super) fn cleared_nothing(&self) -> Option<String> {
        let (pattern, _) = self.clear?;
        let did = self.did.lock().unwrap_or_else(|e| e.into_inner());
        let why = did.why_not.as_ref().filter(|_| did.waits.cleared == 0)?;
        Some(format!(
            "http_rate_limit.clear deleted nothing of '{pattern}' in this run, which waited {} time(s) for the limit ({} ms): {why}",
            did.waits.waits, did.waits.waited_ms
        ))
    }

    /// Sends with `send` what goes to `targets` (method and URL) at the same time, once every route
    /// has room for it.
    pub(super) fn paced<T>(&self, targets: &[(&str, &str)], send: impl FnOnce() -> T) -> T {
        let Some(limit) = self.limit else {
            return send();
        };
        let mut bursts: HashMap<String, usize> = HashMap::new();
        for (method, url) in targets {
            *bursts.entry(route(method, url)).or_default() += 1;
        }
        let (now, wait) = {
            let answered = ANSWERED.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let waits = (bursts.iter()).filter_map(|(route, burst)| {
                Some(wait_for(answered.get(route)?, *burst, limit, now))
            });
            (now, waits.max().unwrap_or_default())
        };
        if !wait.is_zero() {
            self.make_room(now, wait);
        }
        let out = send();
        // The service counted each request somewhere before its answer: the latest it can have been.
        let now = Instant::now();
        let mut answered = ANSWERED.lock().unwrap_or_else(|e| e.into_inner());
        for (route, burst) in bursts {
            let times = answered.entry(route).or_default();
            times.extend(std::iter::repeat_n(now, burst));
            let old = times.len().saturating_sub(limit.max as usize);
            times.drain(..old);
        }
        out
    }

    /// Brings the services to where they are `wait` after `now`: by deleting the counts that end
    /// until then, or else by waiting. What is counted here stays as it was, so the next request
    /// comes here too, and finds that nothing else ends before the same moment.
    fn make_room(&self, now: Instant, wait: Duration) {
        let cleared = (self.clear).map(|(pattern, redis)| clear(redis, pattern, wait));
        let done = matches!(cleared, Some(Ok(())));
        if !done {
            sleep((now + wait).saturating_duration_since(Instant::now()));
        }
        let mut did = self.did.lock().unwrap_or_else(|e| e.into_inner());
        if done {
            did.waits.cleared += 1;
        } else {
            did.waits.waits += 1;
            did.waits.waited_ms += millis(wait);
            did.why_not = cleared.and_then(Result::err).map(|e| format!("{e:#}"));
        }
    }
}

/// Deletes the keys that would be gone after `wait`, and no other: what the service counts for longer
/// (100 in a minute, a block of an hour) stays as the wait would have left it. An error when that
/// does not make the room that the wait would have made, or it cannot be told.
///
/// A count that goes on after `wait` has room: it began after the request that has to leave.
/// Anything else that goes on, as the list of a sliding window, may not have.
fn clear(endpoint: &RedisEndpoint, pattern: &str, wait: Duration) -> Result<()> {
    let wait = i64::try_from(wait.as_millis()).unwrap_or(i64::MAX);
    let mut redis = endpoint.connect()?;
    let found = redis.scan(pattern)?;
    let mut del: Vec<&[u8]> = vec![b"DEL"];
    for key in found.iter().map(String::as_bytes) {
        match redis.command(&[b"PTTL", key])?.as_int()? {
            // It ended since it was found.
            -2 => {}
            ttl if (0..=wait).contains(&ttl) => del.push(key),
            _ => {
                let not_a_count = "a key that is not a count goes on after the wait";
                let value = redis.command(&[b"GET", key]).context(not_a_count)?;
                if !is_a_count(value.as_text()?.as_deref()) {
                    bail!(not_a_count);
                }
            }
        }
    }
    let name = (endpoint.addr(), pattern.to_string());
    let deletes = del.len() > 1;
    if deletes {
        redis.command(&del)?;
    }
    let mut known = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    if deletes {
        known.insert(name);
    } else if !known.contains(&name) {
        match found.len() {
            0 => bail!("no key of its database 0 has that name"),
            n => bail!("the {n} key(s) with that name go on after the wait"),
        }
    }
    Ok(())
}

/// A number of requests, and not the time that some limiters keep in its place. `None` ended since.
fn is_a_count(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.parse::<u64>().is_ok_and(|n| n < 1_000_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: HttpRateLimit = HttpRateLimit {
        max: 3,
        per_ms: 1000,
        clear: None,
    };

    #[test]
    fn whatever_the_id_looks_like_it_is_the_same_route() {
        let of = |path| route("GET", &format!("http://127.0.0.1:18080{path}"));
        let one = of("/orders/42");
        assert_eq!(one, "GET http://127.0.0.1:18080 2");
        for same in ["/orders/not-a-uuid", "/orders/42/", "/orders/42?page=2"] {
            assert_eq!(of(same), one, "{same}");
        }
        assert_ne!(of("/orders"), one);
        assert_ne!(route("GET", "http://127.0.0.1:18180/orders/42"), one);
        assert_ne!(route("DELETE", "http://127.0.0.1:18080/orders/42"), one);
    }

    #[test]
    fn only_a_full_window_waits_and_only_until_there_is_room() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let wait = |answered: &[u64], burst, now| {
            let answered: Vec<Instant> = answered.iter().map(|ms| at(*ms)).collect();
            wait_for(&answered, burst, &LIMIT, at(now)).as_millis()
        };
        assert_eq!(wait(&[], 1, 0), 0);
        assert_eq!(wait(&[0, 10], 1, 20), 0, "there is room for a third");
        assert_eq!(wait(&[0, 10, 20], 1, 30), 975, "until the first one leaves");
        assert_eq!(wait(&[0, 10, 20], 1, 1005), 0);
        assert_eq!(wait(&[0, 10, 20], 2, 30), 985, "a pair needs two to leave");
        assert_eq!(
            wait(&[0, 10, 20], 9, 30),
            995,
            "above the limit: an empty window"
        );
        assert_eq!(wait(&[20], 3, 30), 995);
    }
    #[test]
    fn a_time_is_not_taken_for_a_count() {
        for count in [None, Some("0"), Some("3"), Some("120")] {
            assert!(is_a_count(count), "{count:?}");
        }
        for other in ["1766707200", "1766707200123", "313829423.12", "{}", ""] {
            assert!(!is_a_count(Some(other)), "{other}");
        }
    }
}
