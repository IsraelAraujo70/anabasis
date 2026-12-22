//! Which request goes next: following a given order, or searching with few switches.
//!
//! Requests are numbered from 1, as the user sees them.

use std::collections::BTreeSet;

use crate::explore::SplitMix64;

/// What the burst is asked to do.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Plan {
    /// Release the commands in this order, one request number per command.
    Follow(Vec<usize>),
    /// Run `start` until it ends, then the others. Each switch hands over to another request before
    /// the command of that position (counted from 0 in the whole burst).
    Switch {
        start: usize,
        switches: Vec<(usize, usize)>,
    },
}

/// How a request stands when the next command is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing {
    /// It has a command waiting to be released.
    Ready,
    /// Its command waits in the database for a lock of another connection.
    Blocked,
    /// It was answered.
    Finished,
    /// It has not come to the database: it may be waiting for something else.
    Away,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Choice {
    Release(usize),
    /// The order asks for this request, which is away.
    Missing(usize),
    /// Nobody is ready.
    Nobody,
}

pub(super) struct Chooser {
    plan: Plan,
    current: usize,
    released: usize,
    /// Where the last choice was in a followed order, if it came from there.
    taken: Option<usize>,
    /// Entries of a followed order that no command matched, and commands past its end.
    pub(super) unmatched: usize,
}

impl Chooser {
    pub(super) fn new(plan: Plan) -> Self {
        let current = match &plan {
            Plan::Follow(order) => order.first().copied().unwrap_or(1),
            Plan::Switch { start, .. } => *start,
        };
        Self {
            plan,
            current,
            released: 0,
            taken: None,
            unmatched: 0,
        }
    }

    /// `standing[k]` is how request `k + 1` stands.
    pub(super) fn choose(&mut self, standing: &[Standing]) -> Choice {
        let of = |k: usize| standing.get(k - 1).copied().unwrap_or(Standing::Finished);
        if !standing.contains(&Standing::Ready) {
            return Choice::Nobody;
        }
        let mut wanted = self.current;
        match &mut self.plan {
            Plan::Follow(order) => {
                let before = order.len();
                order.retain(|k| of(*k) != Standing::Finished);
                self.unmatched += before - order.len();
                let mut found = None;
                for (at, k) in order.iter().enumerate() {
                    match of(*k) {
                        Standing::Ready => {
                            found = Some(at);
                            break;
                        }
                        Standing::Away => return Choice::Missing(*k),
                        _ => {}
                    }
                }
                self.taken = found;
                match found {
                    Some(at) => {
                        let k = order.remove(at);
                        return self.release(k);
                    }
                    None => self.unmatched += 1,
                }
            }
            Plan::Switch { switches, .. } => {
                if let Some((_, to)) = switches.iter().find(|(at, _)| *at == self.released) {
                    wanted = *to;
                }
            }
        }
        // The wanted one, or else the next one, in a circle.
        let n = standing.len();
        let next = (0..n)
            .map(|i| (wanted - 1 + i) % n + 1)
            .find(|k| of(*k) == Standing::Ready);
        let Some(k) = next else {
            return Choice::Nobody;
        };
        self.release(k)
    }

    fn release(&mut self, k: usize) -> Choice {
        self.current = k;
        self.released += 1;
        Choice::Release(k)
    }

    /// The command of the last choice was not there any more.
    pub(super) fn take_back(&mut self) {
        self.released -= 1;
        if let Plan::Follow(order) = &mut self.plan {
            match self.taken.take() {
                Some(at) => order.insert(at, self.current),
                None => self.unmatched -= 1,
            }
        }
    }

    /// Entries of a followed order that were never used.
    pub(super) fn left_over(&self) -> usize {
        match &self.plan {
            Plan::Follow(order) => self.unmatched + order.len(),
            Plan::Switch { .. } => 0,
        }
    }
}

/// Chooses the plans of a search, fewest switches first: each request running alone, then every
/// single switch, then random pairs of switches.
///
/// Most races need one switch: one request stops between its read and its write, and another one
/// runs to the end. There are only as many of those as commands, so a small budget covers them.
pub struct Planner {
    requests: usize,
    /// All requests are the same, so it does not matter which one goes first.
    identical: bool,
    rng: SplitMix64,
    /// Requests not yet run first, in order.
    starts: Vec<usize>,
    queue: Vec<Plan>,
    tried: BTreeSet<Plan>,
    /// The request that ran first in the last plan without switches.
    measuring: Option<usize>,
    longest: usize,
    seed: u64,
    /// How many requests have to run first, each alone, before every single switch is known.
    start_runs: usize,
    /// Single switches known so far (of the requests that already ran first) that hand over before
    /// the request is answered, and how many of them were handed out.
    known: usize,
    handed_out: usize,
    /// All single switches known so far, also the ones after the answer, which are tried too.
    known_all: usize,
    /// Switches of the queue at a position below this one are before the answer.
    queue_limit: usize,
}

/// How much of the single switches a search covered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reach {
    /// Single switches tried.
    pub tried: usize,
    /// Single switches there are, or the ones known so far when `exact` is false.
    pub total: usize,
    /// False while some request has not run first: its switches are not counted yet.
    pub exact: bool,
}

impl Reach {
    /// Every single switch was tried.
    pub fn complete(&self) -> bool {
        self.exact && self.tried == self.total
    }
}

impl Planner {
    pub fn new(requests: usize, identical: bool, seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed);
        let mut starts: Vec<usize> = (1..=if identical { 1 } else { requests }).collect();
        if seed != 0 {
            shuffle(&mut rng, &mut starts);
        }
        starts.reverse();
        Self {
            requests,
            identical,
            rng,
            start_runs: starts.len(),
            starts,
            queue: Vec::new(),
            tried: BTreeSet::new(),
            measuring: None,
            longest: 0,
            seed,
            known: 0,
            handed_out: 0,
            known_all: 0,
            queue_limit: 0,
        }
    }

    /// How many of the single switches the plans handed out so far tried, and of how many.
    pub fn reach(&self) -> Reach {
        Reach {
            tried: self.handed_out,
            total: self.known,
            exact: self.starts.is_empty() && self.measuring.is_none(),
        }
    }

    /// Schedules that try every single switch, once the total is known. The switches after the
    /// answer of a request are tried too (and come in the same order), so they are in the count.
    pub fn schedules_to_cover(&self) -> Option<usize> {
        self.reach()
            .exact
            .then_some(self.start_runs + self.known_all)
    }

    /// The next plan, given the order in which the last one released its commands and, for each
    /// request, how many of them went before it was answered (`BurstReport::before_answer`; empty
    /// when not known, and then all count). `None` when there is nothing new to try.
    pub fn next(&mut self, last_order: &[usize], before_answer: &[usize]) -> Option<Plan> {
        self.longest = self.longest.max(last_order.len());
        if let Some(start) = self.measuring.take() {
            self.queue = self.single_switches(start, last_order, before_answer);
        }
        let plan = match self.queue.pop() {
            Some(plan) => {
                let at = match &plan {
                    Plan::Switch { switches, .. } => switches.first().map(|(at, _)| *at),
                    Plan::Follow(_) => None,
                };
                self.handed_out += usize::from(at.is_some_and(|at| at < self.queue_limit));
                plan
            }
            None => match self.starts.pop() {
                Some(start) => {
                    self.measuring = Some(start);
                    Plan::Switch {
                        start,
                        switches: Vec::new(),
                    }
                }
                None => self.random_pair()?,
            },
        };
        self.tried.insert(plan.clone());
        Some(plan)
    }

    /// Stops `start` before each of its commands but the first, for each of the others.
    fn single_switches(
        &mut self,
        start: usize,
        order: &[usize],
        before_answer: &[usize],
    ) -> Vec<Plan> {
        let own = order.iter().filter(|k| **k == start).count();
        // Commands the service sends once `start` is answered are tried like the others, but are
        // not counted: the switch there hands over only because `start` is already done.
        let before = before_answer.get(start - 1).map_or(own, |n| (*n).min(own));
        let others: Vec<usize> = (1..=self.requests).filter(|k| *k != start).collect();
        let others = if self.identical {
            &others[..1]
        } else {
            &others
        };
        let mut plans: Vec<Plan> = Vec::new();
        for at in 1..own {
            for to in others {
                plans.push(Plan::Switch {
                    start,
                    switches: vec![(at, *to)],
                });
            }
        }
        if self.seed != 0 {
            shuffle(&mut self.rng, &mut plans);
        }
        plans.reverse();
        self.known += before.saturating_sub(1) * others.len();
        self.known_all += plans.len();
        self.queue_limit = before;
        plans
    }

    fn random_pair(&mut self) -> Option<Plan> {
        if self.longest < 3 {
            return None;
        }
        for _ in 0..64 {
            let start = 1 + self.rng.gen_range(self.requests);
            let first = 1 + self.rng.gen_range(self.longest - 2);
            let second = first + 1 + self.rng.gen_range(self.longest - first - 1);
            let other = |rng: &mut SplitMix64, not: usize| {
                let k = 1 + rng.gen_range(self.requests - 1);
                if k >= not { k + 1 } else { k }
            };
            let to = other(&mut self.rng, start);
            let back = other(&mut self.rng, to);
            let plan = Plan::Switch {
                start,
                switches: vec![(first, to), (second, back)],
            };
            if !self.tried.contains(&plan) {
                return Some(plan);
            }
        }
        None
    }
}

fn shuffle<T>(rng: &mut SplitMix64, items: &mut [T]) {
    for i in (1..items.len()).rev() {
        items.swap(i, rng.gen_range(i + 1));
    }
}

#[cfg(test)]
mod tests {
    use super::Standing::{Away, Blocked, Finished, Ready};
    use super::*;

    /// Runs `plan` on requests with these many commands and no locks.
    fn run(plan: Plan, commands: &[usize]) -> Vec<usize> {
        let mut left = commands.to_vec();
        let mut chooser = Chooser::new(plan);
        let mut order = Vec::new();
        loop {
            let standing: Vec<Standing> = left
                .iter()
                .map(|n| if *n > 0 { Ready } else { Finished })
                .collect();
            let Choice::Release(k) = chooser.choose(&standing) else {
                return order;
            };
            left[k - 1] -= 1;
            order.push(k);
        }
    }

    fn orders(requests: &[usize], identical: bool, seed: u64, budget: usize) -> Vec<Vec<usize>> {
        let mut planner = Planner::new(requests.len(), identical, seed);
        let mut orders: Vec<Vec<usize>> = Vec::new();
        while orders.len() < budget {
            let last = orders.last().cloned().unwrap_or_default();
            let Some(plan) = planner.next(&last, &[]) else {
                break;
            };
            orders.push(run(plan, requests));
        }
        orders
    }

    #[test]
    fn a_search_starts_with_every_single_switch() {
        let first = orders(&[3, 3], true, 0, 3);
        let expected = [[1, 1, 1, 2, 2, 2], [1, 2, 2, 2, 1, 1], [1, 1, 2, 2, 2, 1]];
        assert_eq!(first, expected);
        // Different requests: each of them gets to be the one that is stopped.
        let both = orders(&[3, 2], false, 0, 5);
        let expected = [
            [1, 1, 1, 2, 2],
            [1, 2, 2, 1, 1],
            [1, 1, 2, 2, 1],
            [2, 2, 1, 1, 1],
            [2, 1, 1, 1, 2],
        ];
        assert_eq!(both, expected);
    }

    #[test]
    fn a_seed_gives_the_same_search_and_another_one_a_different_one() {
        let search = |seed| orders(&[9, 9], false, seed, 40);
        assert_eq!(search(7), search(7));
        assert_ne!(search(7), search(8));
        // Requests of one command have two orders, and the search ends there.
        assert_eq!(orders(&[1, 1], false, 0, 40), [[1, 2], [2, 1]]);
    }

    /// Runs the planner for `budget` schedules and says how much of the single switches it reached.
    fn reached(
        requests: &[usize],
        identical: bool,
        seed: u64,
        budget: usize,
    ) -> (Reach, Option<usize>) {
        reached_after(requests, identical, seed, budget, &[])
    }

    /// The same, when each request was answered after this many of its commands.
    fn reached_after(
        requests: &[usize],
        identical: bool,
        seed: u64,
        budget: usize,
        answered: &[usize],
    ) -> (Reach, Option<usize>) {
        let mut planner = Planner::new(requests.len(), identical, seed);
        let mut last: Vec<usize> = Vec::new();
        for _ in 0..budget {
            let Some(plan) = planner.next(&last, answered) else {
                break;
            };
            last = run(plan, requests);
        }
        (planner.reach(), planner.schedules_to_cover())
    }

    fn reach(tried: usize, total: usize, exact: bool) -> Reach {
        Reach {
            tried,
            total,
            exact,
        }
    }

    #[test]
    fn a_search_that_tried_every_single_switch_says_so() {
        // 3 commands each, the same request: 2 switches, and one run to count them.
        let (done, cover) = reached(&[3, 3], true, 0, 3);
        assert_eq!(done, reach(2, 2, true));
        assert!(done.complete());
        assert_eq!(cover, Some(3));
        // More budget than there is to try changes nothing.
        assert_eq!(reached(&[3, 3], true, 0, 40).0, done);
    }

    #[test]
    fn a_search_that_stopped_early_says_how_far_it_got() {
        let (done, cover) = reached(&[10, 10], true, 0, 4);
        assert_eq!(done, reach(3, 9, true));
        assert!(!done.complete());
        assert_eq!(cover, Some(10));
    }

    #[test]
    fn the_total_is_not_known_before_every_request_ran_first() {
        // Request 1 ran and was counted, request 2 has not run first.
        let (done, cover) = reached(&[10, 5], false, 0, 3);
        assert_eq!(done, reach(2, 9, false));
        assert!(!done.complete());
        assert_eq!(cover, None);
        // Request 2 is running first, and its switches are not known until the run ends.
        assert_eq!(reached(&[3, 3], false, 0, 4).0, reach(2, 2, false));
        // Nothing was counted yet.
        assert_eq!(reached(&[3, 3], false, 0, 1).0, reach(0, 0, false));
        let (done, cover) = reached(&[3, 3], false, 0, 8);
        assert_eq!(done, reach(4, 4, true));
        assert_eq!(cover, Some(6));
    }

    #[test]
    fn a_switch_after_the_answer_is_tried_but_not_counted() {
        // 5 commands each, answered after the third: the other two are sent when it is over.
        let (done, cover) = reached_after(&[5, 5], true, 0, 3, &[3, 3]);
        assert_eq!(done, reach(2, 2, true));
        assert!(done.complete());
        // Every switch is still tried, in the same order, and `cover` counts them.
        assert_eq!(cover, Some(5));
        let (late, _) = reached_after(&[5, 5], true, 0, 6, &[3, 3]);
        assert_eq!(late, done);
        let search = |answered: &[usize]| {
            let mut planner = Planner::new(2, true, 0);
            let mut last: Vec<usize> = Vec::new();
            let mut plans = Vec::new();
            for _ in 0..8 {
                let Some(plan) = planner.next(&last, answered) else {
                    break;
                };
                last = run(plan.clone(), &[5, 5]);
                plans.push(plan);
            }
            plans
        };
        assert_eq!(search(&[3, 3]), search(&[]));
        // Without the answers, all count.
        assert_eq!(reached_after(&[5, 5], true, 0, 5, &[]).0, reach(4, 4, true));
    }

    #[test]
    fn requests_of_one_command_have_nothing_to_switch() {
        let (done, _) = reached(&[1, 1], false, 0, 40);
        assert_eq!(done, reach(0, 0, true));
        assert!(done.complete());
    }

    #[test]
    fn an_order_is_followed_as_far_as_the_database_allows() {
        let mut chooser = Chooser::new(Plan::Follow(vec![2, 1, 1, 2]));
        assert_eq!(chooser.choose(&[Ready, Blocked]), Choice::Release(1));
        // Request 1 ended early: its other entry is dropped.
        assert_eq!(chooser.choose(&[Finished, Ready]), Choice::Release(2));
        assert_eq!(chooser.choose(&[Finished, Ready]), Choice::Release(2));
        // One command more than the order has.
        assert_eq!(chooser.choose(&[Finished, Ready]), Choice::Release(2));
        assert_eq!(chooser.left_over(), 2);
    }

    #[test]
    fn a_choice_that_is_taken_back_is_made_again() {
        let ready = [Standing::Ready, Standing::Ready];
        let mut chooser = Chooser::new(Plan::Follow(vec![2, 1]));
        assert_eq!(chooser.choose(&ready), Choice::Release(2));
        chooser.take_back();
        let next: Vec<Choice> = (0..2).map(|_| chooser.choose(&ready)).collect();
        assert_eq!(next, [Choice::Release(2), Choice::Release(1)]);
        // Past its end.
        chooser.choose(&ready);
        chooser.take_back();
        assert_eq!(chooser.left_over(), 0);
    }

    #[test]
    fn an_order_waits_for_the_request_it_asks_for() {
        let mut chooser = Chooser::new(Plan::Follow(vec![2, 1]));
        assert_eq!(chooser.choose(&[Ready, Away]), Choice::Missing(2));
        assert_eq!(chooser.choose(&[Ready, Ready]), Choice::Release(2));
        assert_eq!(chooser.choose(&[Away, Away]), Choice::Nobody);
    }
}
