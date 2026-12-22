//! The states a search has numbered: how it came to each, and those it holds as values. A safety check
//! keeps little else of an expanded state, so this is kept small.
use crate::codec::{get_u, put_u};
use crate::eval::StateRef;
use std::collections::VecDeque;
use std::ops::{Index, IndexMut};
use std::rc::Rc;

/// How the search came to a state.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Origin {
    /// the state it is a successor of, and by which action; None for an initial state
    pub from: Option<(usize, usize)>,
    /// its fingerprint, if the state may be released: `Checker::rebuild_trace` knows it again by that
    /// (also with `-continue` and workers: `Checker::steps_again`)
    pub fp: Option<u64>,
}

/// The origins of the states, in the order of their numbers: mostly two bytes each and the
/// fingerprint. They are in blocks, because an array is in memory twice while it grows.
#[derive(Default)]
pub struct Origins {
    blocks: Vec<Block>,
    /// the parent + 1 of the last state (0: an initial state)
    parent: usize,
    len: usize,
}
struct Block {
    /// the number of its first state, and `Origins::parent` before it
    first: usize,
    parent: usize,
    /// Per state: how far its parent is past that of the state before (the search is breadth-first, so
    /// mostly 0 or 1) with a bit for whether it has a fingerprint, its action (both by `put_u`), and
    /// the fingerprint.
    bytes: Vec<u8>,
}
/// The bytes of a block (which is read from its start), and the most one state takes of them.
const BLOCK: usize = 1024;
const ORIGIN_MAX: usize = 5 + 5 + 8;
impl Block {
    fn iter(&self) -> impl Iterator<Item = Origin> + '_ {
        let (mut pos, mut parent) = (0, self.parent);
        std::iter::from_fn(move || {
            self.bytes.get(pos)?;
            let head = get_u(&self.bytes, &mut pos);
            parent += (head >> 1) as usize;
            let action = get_u(&self.bytes, &mut pos) as usize;
            let fp = (head & 1 == 1).then(|| {
                pos += 8;
                u64::from_le_bytes(self.bytes[pos - 8..pos].try_into().unwrap())
            });
            Some(Origin { from: parent.checked_sub(1).map(|p| (p, action)), fp })
        })
    }
}
impl Origins {
    #[inline]
    pub fn push(&mut self, o: Origin) {
        if self.blocks.last().is_none_or(|b| b.bytes.len() + ORIGIN_MAX > BLOCK) {
            self.blocks.push(Block { first: self.len, parent: self.parent, bytes: Vec::with_capacity(BLOCK) });
        }
        let bytes = &mut self.blocks.last_mut().unwrap().bytes;
        let (parent, action) = o.from.map_or((0, 0), |(p, a)| (p + 1, a));
        let past = parent.checked_sub(self.parent).expect("states are numbered in the order of their parents");
        put_u(bytes, (past as u64) << 1 | o.fp.is_some() as u64);
        put_u(bytes, action as u64);
        if let Some(fp) = o.fp {
            bytes.extend_from_slice(&fp.to_le_bytes());
        }
        self.parent = parent;
        self.len += 1;
    }
    pub fn iter(&self) -> impl Iterator<Item = Origin> + '_ {
        self.blocks.iter().flat_map(Block::iter)
    }
    /// The states found from state `p`, each with its number.
    pub fn found_from(&self, p: usize) -> impl Iterator<Item = (usize, Origin)> + '_ {
        let blocks = &self.blocks[self.blocks.partition_point(|b| b.parent <= p) - 1..];
        let parent = |(_, o): &(usize, Origin)| o.from.map(|(parent, _)| parent);
        (blocks[0].first..).zip(blocks.iter().flat_map(Block::iter)).skip_while(move |o| parent(o) < Some(p)).take_while(move |o| parent(o) == Some(p))
    }
    pub fn get(&self, i: usize) -> Origin {
        let block = &self.blocks[self.blocks.partition_point(|b| b.first <= i) - 1];
        block.iter().nth(i - block.first).expect("the origin of a state that has no number")
    }
}

/// The states by number. One that is not held as values (it is a row of ids, bytes, in the state store
/// or released: `Checker::state_at`) is the placeholder, and takes room only between the released
/// states and one that is held.
pub struct States {
    /// the states from `base` to the last one held; those before `base` have been released
    held: VecDeque<StateRef>,
    base: usize,
    len: usize,
    placeholder: StateRef,
}
impl States {
    pub fn new(placeholder: StateRef) -> States {
        States { held: VecDeque::new(), base: 0, len: 0, placeholder }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn clear(&mut self) {
        self.held.clear();
        (self.base, self.len) = (0, 0);
    }
    #[inline]
    pub fn push(&mut self, s: StateRef) {
        let i = self.len;
        self.len += 1;
        if !Rc::ptr_eq(&s, &self.placeholder) {
            self[i] = s;
        }
    }
    /// Lets go of the states before `upto`, for good.
    #[inline]
    pub fn release(&mut self, upto: usize) {
        while self.base < upto && self.held.pop_front().is_some() {
            self.base += 1;
        }
        self.base = self.base.max(upto);
    }
}
impl Index<usize> for States {
    type Output = StateRef;
    #[inline]
    fn index(&self, i: usize) -> &StateRef {
        assert!(i < self.len);
        i.checked_sub(self.base).and_then(|k| self.held.get(k)).unwrap_or(&self.placeholder)
    }
}
impl IndexMut<usize> for States {
    #[inline]
    fn index_mut(&mut self, i: usize) -> &mut StateRef {
        assert!((self.base..self.len).contains(&i), "a state that was released is not held again");
        while self.held.len() <= i - self.base {
            self.held.push_back(self.placeholder.clone());
        }
        &mut self.held[i - self.base]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Origins come back as they were pushed, over several blocks and with numbers of several bytes.
    #[test]
    fn origins_are_read_back() {
        let origin = |i: usize| Origin { from: i.checked_sub(200).map(|k| (k / 3 * (k / 3), k % 300)), fp: (i % 7 != 0).then(|| (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)) };
        let all: Vec<Origin> = (0..1000).map(origin).collect();
        let mut origins = Origins::default();
        assert_eq!(origins.iter().count(), 0);
        all.iter().for_each(|&o| origins.push(o));
        assert_eq!(origins.iter().collect::<Vec<_>>(), all);
        assert_eq!((0..all.len()).map(|i| origins.get(i)).collect::<Vec<_>>(), all);
    }
}
