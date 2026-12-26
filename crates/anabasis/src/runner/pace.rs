//! Client side of a service's rate limit (`http_rate_limit`): a request waits only when the route it
//! goes to already took as many as the service accepts, so a run is as fast as the limit lets it be.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::cause::{RateLimitWaits, millis};
use crate::config::{HttpRateLimit, ProjectConfig};
use crate::redis::{RedisEndpoint, Resp};

use super::RunTarget;

/// The service counts in whole milliseconds of its own clock.
const MARGIN: Duration = Duration::from_millis(5);

/// What is known of services that count together. It outlives a run, because a service kept for the
/// next one (`lifecycle.reuse_environment`) still counts what it answered.
struct Record {
    began: Instant,
    /// How much later it is for the services than it is here, by [`skip`].
    skipped: Duration,
    /// When the requests of each route were answered, by [`Record::now`]. The port of a service
    /// tells it from the others.
    answered: HashMap<String, Vec<Duration>>,
    /// The services that had a count ended by [`skip`]: those are the keys of their limiter, so when
    /// none is left there is room.
    known: HashSet<String>,
}

impl Default for Record {
    fn default() -> Self {
        Self {
            began: Instant::now(),
            skipped: Duration::ZERO,
            answered: HashMap::new(),
            known: HashSet::new(),
        }
    }
}

impl Record {
    fn now(&self) -> Duration {
        self.began.elapsed() + self.skipped
    }
}

/// By the Redis and the keys of `http_rate_limit.clear`, which all go on together, and never with
/// those of another slot. Without `clear` nothing but time makes them go on, and one is enough.
static RECORDS: LazyLock<Mutex<HashMap<String, Record>>> = LazyLock::new(Mutex::default);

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

fn window_of(limit: &HttpRateLimit) -> Duration {
    Duration::from_millis(limit.per_ms) + MARGIN
}

/// How long until the route that answered at `answered` takes `burst` more requests at once. A burst
/// above the limit waits for a window with nothing in it, to find the service as a first one does.
fn wait_for(answered: &[Duration], burst: usize, limit: &HttpRateLimit, now: Duration) -> Duration {
    let keep = (limit.max as usize).saturating_sub(burst);
    // The newest one that has to leave the window.
    let Some(leaves) = answered.len().checked_sub(keep + 1) else {
        return Duration::ZERO;
    };
    (answered[leaves] + window_of(limit)).saturating_sub(now)
}

/// Keeps the requests of one run to the limit of its services.
pub(super) struct Pacing<'a> {
    limit: Option<&'a HttpRateLimit>,
    /// The keys of `http_rate_limit.clear` and the Redis they are in.
    clear: Option<(&'a str, &'a RedisEndpoint)>,
    /// Whose [`Record`] it is, also when this run waits.
    counted_in: String,
    /// Which services: another commit or other variables may count under other names.
    services: String,
    /// By the clock of the record.
    began: Duration,
    did: Mutex<Did>,
}

#[derive(Default)]
struct Did {
    waits: RateLimitWaits,
    /// Why the last wait was slept, though there was something to clear.
    why_not: Option<String>,
    /// Nobody knows how much time the services counted.
    unsure: Option<String>,
}

impl<'a> Pacing<'a> {
    /// Without `clears` every wait is slept, as without `clear`.
    pub(super) fn new(config: &'a ProjectConfig, target: &'a RunTarget, clears: bool) -> Self {
        let limit = config.http_rate_limit.as_ref();
        let keys = limit.and_then(|l| l.clear.as_ref()).map(|c| &*c.redis);
        let clear = keys.zip(target.redis.as_ref());
        let counted_in = clear.map(|(keys, redis)| format!("{} {keys}", redis.addr()));
        let services = (&target.sha, &target.applied_flags, &target.applied_env);
        let mut pacing = Self {
            limit,
            clear: clear.filter(|_| clears),
            counted_in: counted_in.unwrap_or_default(),
            services: format!("{services:?}"),
            began: Duration::ZERO,
            did: Mutex::default(),
        };
        pacing.began = pacing.with_record(|record| record.now());
        pacing
    }

    fn with_record<T>(&self, with: impl FnOnce(&mut Record) -> T) -> T {
        let mut records = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
        with(records.entry(self.counted_in.clone()).or_default())
    }

    pub(super) fn waits(&self) -> RateLimitWaits {
        self.did.lock().unwrap_or_else(|e| e.into_inner()).waits
    }

    /// What to say of a run that waited and never had a count to end: the pattern may be wrong.
    pub(super) fn cleared_nothing(&self) -> Option<String> {
        let (pattern, _) = self.clear?;
        let did = self.did.lock().unwrap_or_else(|e| e.into_inner());
        let why = did.why_not.as_ref().filter(|_| did.waits.cleared == 0)?;
        Some(format!(
            "http_rate_limit.clear ended no count of '{pattern}' in this run, which waited {} time(s) for the limit ({} ms): {why}",
            did.waits.waits, did.waits.waited_ms
        ))
    }

    /// Why no answer of this run says anything.
    pub(super) fn unsure(&self) -> Option<String> {
        let did = self.did.lock().unwrap_or_else(|e| e.into_inner());
        did.unsure.clone()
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
        let (now, wait) = self.with_record(|record| {
            let now = record.now();
            let waits = (bursts.iter()).filter_map(|(route, burst)| {
                Some(wait_for(record.answered.get(route)?, *burst, limit, now))
            });
            (now, waits.max().unwrap_or_default())
        });
        if !wait.is_zero() {
            // Not for what a run before was answered, whose counts may be gone with its services.
            let is_of_this_run = now + wait >= self.began + window_of(limit);
            self.make_room(limit, wait, is_of_this_run);
        }
        let out = send();
        // The service counted each request somewhere before its answer: the latest it can have been.
        self.with_record(|record| {
            let now = record.now();
            for (route, burst) in bursts {
                let times = record.answered.entry(route).or_default();
                times.extend(std::iter::repeat_n(now, burst));
                let old = times.len().saturating_sub(limit.max as usize);
                times.drain(..old);
            }
        });
        out
    }

    /// Brings the services to where they are after `wait`: by taking that much from the time that
    /// each count has left, or else by waiting.
    fn make_room(&self, limit: &HttpRateLimit, wait: Duration, is_of_this_run: bool) {
        let began = Instant::now();
        // Redis counts whole milliseconds, and both clocks have to go on by the same.
        let whole = Duration::from_millis(millis(wait + Duration::from_micros(999)));
        let known = self.with_record(|record| record.known.contains(&self.services));
        let skipped =
            (self.clear).map(|(keys, redis)| skip(redis, keys, whole, limit.per_ms, known));
        let mut did = self.did.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(Skip::Done { ended }) = skipped {
            self.with_record(|record| {
                record.skipped += whole;
                if ended {
                    record.known.insert(self.services.clone());
                }
            });
            did.waits.cleared += 1;
            return;
        }
        sleep(wait.saturating_sub(began.elapsed()));
        did.waits.waits += 1;
        did.waits.waited_ms += millis(began.elapsed());
        match skipped {
            Some(Skip::Nothing(why)) if is_of_this_run => did.why_not = Some(why),
            Some(Skip::Unsure(why)) => did.unsure = Some(why),
            _ => {}
        }
    }
}

enum Skip {
    /// The services are where they would be after the wait, and whether some count ended.
    Done { ended: bool },
    /// They are where they were, and why.
    Nothing(String),
    /// They are at one or the other.
    Unsure(String),
}

/// Takes ARGV[1] ms from the time that each key has left, and so deletes the ones that end by then. It
/// looks at every key before it changes one, and nobody else gets in between.
///
/// Only a count that ends by itself goes on with its time. A list of a sliding window has the times
/// in it. And a count kept for longer than the window, ARGV[2] ms, may be of a window that begins
/// with each second of the clock, and not sooner because its key ends. When no count ends, ARGV[3]
/// says whether these are known to be the keys of the limiter.
///
/// A number: done, and how many ended. A text: why nothing changed. A list: why only some did.
const SKIP: &str = r"
local wait, window, counts, ends = tonumber(ARGV[1]), tonumber(ARGV[2]), {}, 0
for _, key in ipairs(KEYS) do
  local left = redis.call('PTTL', key)
  if left ~= -2 then
    local value = redis.pcall('GET', key)
    if type(value) ~= 'string' or #value > 6 or not string.match(value, '^%d+$') then
      return 'there is a key that is not a count'
    end
    if left > window and left <= 2 * window then
      return 'there is a count that may be kept for longer than its window'
    end
    if left >= 0 then counts[#counts + 1] = { key, left } end
    if left >= 0 and left <= wait then ends = ends + 1 end
  end
end
if ends == 0 and ARGV[3] ~= 'known' then
  return #KEYS == 0 and 'no key of its database 0 has that name' or 'every key with that name goes on after the wait'
end
for i, count in ipairs(counts) do
  local done = redis.pcall('PEXPIRE', count[1], math.max(count[2] - wait, 0))
  if type(done) == 'table' then
    return i == 1 and done.err or { done.err }
  end
end
return ends
";

/// Does to the counts of the limiter what `wait` would have done. A longer window (100 in a minute)
/// and a block go on, as far as they would be by then, so what they refuse is the same.
fn skip(endpoint: &RedisEndpoint, pattern: &str, wait: Duration, per_ms: u64, known: bool) -> Skip {
    let found = endpoint
        .connect()
        .and_then(|mut redis| Ok((redis.scan(pattern)?, redis)));
    let (keys, mut redis) = match found {
        Ok(found) => found,
        Err(e) => return Skip::Nothing(format!("{e:#}")),
    };
    let (many, wait) = (keys.len().to_string(), millis(wait).to_string());
    let (window, known) = (per_ms.to_string(), if known { "known" } else { "" });
    let mut eval: Vec<&[u8]> = vec![b"EVAL", SKIP.as_bytes(), many.as_bytes()];
    eval.extend(keys.iter().map(String::as_bytes));
    eval.extend([wait.as_bytes(), window.as_bytes(), known.as_bytes()]);
    match redis.ask(&eval) {
        Ok(Resp::Integer(ends)) => Skip::Done { ended: ends > 0 },
        Ok(Resp::Error(why)) => Skip::Nothing(why),
        Ok(other) => match other.as_text() {
            Ok(Some(why)) => Skip::Nothing(why),
            _ => Skip::Unsure(format!(
                "http_rate_limit.clear: only some counts went on, so what the services counted is not known: {other:?}"
            )),
        },
        // It may have run, and only its answer did not come.
        Err(e) => Skip::Unsure(format!(
            "http_rate_limit.clear: Redis stopped answering, so what the services counted is not known: {e:#}"
        )),
    }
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
        let at = Duration::from_millis;
        let wait = |answered: &[u64], burst, now| {
            let answered: Vec<Duration> = answered.iter().map(|ms| at(*ms)).collect();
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
    fn what_may_have_changed_is_neither_done_nor_nothing() {
        use std::io::{Read, Write};
        // Finds no key, and says `answer` when it is asked to change something.
        let told = |answer: &'static str| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let redis = RedisEndpoint::loopback(listener.local_addr().unwrap().port(), None);
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                for says in ["*2\r\n$1\r\n0\r\n*0\r\n", answer] {
                    let _ = stream.read(&mut [0; 4096]).unwrap();
                    stream.write_all(says.as_bytes()).unwrap();
                }
            });
            let skipped = skip(&redis, "throttle:*", Duration::from_secs(1), 1000, false);
            server.join().unwrap();
            skipped
        };
        assert!(matches!(told(":2\r\n"), Skip::Done { ended: true }));
        for nothing in ["$2\r\nno\r\n", "-NOPERM no\r\n"] {
            assert!(matches!(told(nothing), Skip::Nothing(_)), "{nothing}");
        }
        for unsure in ["", ":", "*1\r\n$2\r\nno\r\n"] {
            assert!(matches!(told(unsure), Skip::Unsure(_)), "{unsure}");
        }
    }
}
