//! Client side of a service's rate limit (`http_rate_limit`): a request waits only when the route it
//! goes to already took as many as the service accepts, so a run is as fast as the limit lets it be.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::config::HttpRateLimit;

/// The service counts in whole milliseconds of its own clock.
const MARGIN: Duration = Duration::from_millis(5);

/// When the requests of each route were answered. It outlives a run, because a service kept for the
/// next one (`lifecycle.reuse_environment`) still counts them; its port tells it from the others.
static ANSWERED: LazyLock<Mutex<HashMap<String, Vec<Instant>>>> = LazyLock::new(Mutex::default);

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

/// Sends with `send` what goes to `targets` (method and URL) at the same time, once every route has
/// room for it.
pub(super) fn paced<T>(
    limit: Option<&HttpRateLimit>,
    targets: &[(&str, &str)],
    send: impl FnOnce() -> T,
) -> T {
    let _on_its_way = wait_for_room(limit, targets);
    send()
}

/// Requests that the service may still count: each route has them from when this is dropped, or from
/// [`OnItsWay::counted_by`].
pub(super) struct OnItsWay<'a> {
    limit: Option<&'a HttpRateLimit>,
    bursts: HashMap<String, usize>,
    counted_by: Option<Instant>,
}

impl OnItsWay<'_> {
    pub(super) fn counted_by(mut self, at: Instant) {
        self.counted_by = Some(at);
    }
}

/// Waits until every route has room for what goes to `targets`. Drop what it gives once each of them
/// was answered, or is known to have been counted.
pub(super) fn wait_for_room<'a>(
    limit: Option<&'a HttpRateLimit>,
    targets: &[(&str, &str)],
) -> OnItsWay<'a> {
    let mut bursts: HashMap<String, usize> = HashMap::new();
    let Some(limit) = limit else {
        return OnItsWay {
            limit,
            bursts,
            counted_by: None,
        };
    };
    for (method, url) in targets {
        *bursts.entry(route(method, url)).or_default() += 1;
    }
    let wait = {
        let answered = ANSWERED.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        bursts
            .iter()
            .filter_map(|(route, burst)| Some(wait_for(answered.get(route)?, *burst, limit, now)))
            .max()
            .unwrap_or_default()
    };
    sleep(wait);
    OnItsWay {
        limit: Some(limit),
        bursts,
        counted_by: None,
    }
}

impl Drop for OnItsWay<'_> {
    fn drop(&mut self) {
        let Some(limit) = self.limit else { return };
        // The service counted each request somewhere before its answer: the latest it can have been.
        let at = self.counted_by.unwrap_or_else(Instant::now);
        let mut answered = ANSWERED.lock().unwrap_or_else(|e| e.into_inner());
        for (route, burst) in self.bursts.drain() {
            let times = answered.entry(route).or_default();
            times.extend(std::iter::repeat_n(at, burst));
            let old = times.len().saturating_sub(limit.max as usize);
            times.drain(..old);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: HttpRateLimit = HttpRateLimit {
        max: 3,
        per_ms: 1000,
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
}
