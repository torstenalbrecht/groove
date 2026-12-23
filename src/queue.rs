//! What plays next. No I/O, so it can be tested exhaustively.

use crate::model::Track;
use rand::seq::SliceRandom;
use std::collections::VecDeque;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

#[derive(Default)]
pub struct Queue {
    items: Vec<Arc<Track>>,
    /// Play order as indices into `items`.
    order: Vec<usize>,
    pos: usize,
    /// Songs the user queued by hand; they go before the rest of the list.
    manual: VecDeque<Arc<Track>>,
    current: Option<Arc<Track>>,
    pub shuffle: bool,
    pub repeat: Repeat,
}

impl Queue {
    /// Starts a new list. `start: None` means "anywhere" (random when shuffling).
    pub fn set(&mut self, tracks: Vec<Arc<Track>>, start: Option<usize>) -> Option<Arc<Track>> {
        let mut first = None;
        self.items.clear();
        for (i, t) in tracks.into_iter().enumerate() {
            if t.playable() {
                if first.is_none() && start.is_some_and(|s| i >= s) {
                    first = Some(self.items.len());
                }
                self.items.push(t);
            }
        }
        self.order = (0..self.items.len()).collect();
        self.pos = first.unwrap_or(0);
        if self.shuffle {
            self.mix(first);
        }
        self.current = self.order.get(self.pos).map(|&i| self.items[i].clone());
        self.current.clone()
    }

    fn mix(&mut self, first: Option<usize>) {
        self.order.shuffle(&mut rand::rng());
        if let Some(f) = first
            && let Some(p) = self.order.iter().position(|&i| i == f)
        {
            self.order.swap(0, p);
        }
        self.pos = 0;
    }

    pub fn set_shuffle(&mut self, on: bool) {
        if self.shuffle == on {
            return;
        }
        self.shuffle = on;
        let Some(&here) = self.order.get(self.pos) else { return };
        if on {
            self.mix(Some(here));
        } else {
            self.order.sort_unstable();
            self.pos = self.order.binary_search(&here).unwrap_or(0);
        }
    }

    pub fn current(&self) -> Option<&Arc<Track>> {
        self.current.as_ref()
    }

    fn step(&self) -> Option<usize> {
        if self.pos + 1 < self.order.len() {
            Some(self.pos + 1)
        } else if self.repeat == Repeat::All && !self.order.is_empty() {
            Some(0)
        } else {
            None
        }
    }

    /// `auto` is true when a song ended by itself; only then does "repeat one" apply.
    pub fn peek(&self, auto: bool) -> Option<Arc<Track>> {
        if auto && self.repeat == Repeat::One {
            return self.current.clone();
        }
        self.manual.front().cloned().or_else(|| self.step().map(|p| self.items[self.order[p]].clone()))
    }

    pub fn advance(&mut self, auto: bool) -> Option<Arc<Track>> {
        let next = self.peek(auto)?;
        if !(auto && self.repeat == Repeat::One) && self.manual.pop_front().is_none() {
            self.pos = self.step().expect("peek found one");
        }
        self.current = Some(next);
        self.current.clone()
    }

    pub fn back(&mut self) -> Option<Arc<Track>> {
        if self.order.is_empty() {
            return self.current.clone();
        }
        // After a hand-queued song, "back" returns to the list position it interrupted.
        let here = self.items[self.order[self.pos]].clone();
        let interrupted = self.current.as_ref().is_some_and(|c| !Arc::ptr_eq(c, &here));
        if !interrupted {
            self.pos = match self.pos {
                0 if self.repeat == Repeat::All => self.order.len() - 1,
                p => p.saturating_sub(1),
            };
        }
        self.current = Some(self.items[self.order[self.pos]].clone());
        self.current.clone()
    }

    pub fn enqueue(&mut self, tracks: impl IntoIterator<Item = Arc<Track>>) -> usize {
        let before = self.manual.len();
        self.manual.extend(tracks.into_iter().filter(|t| t.playable()));
        self.manual.len() - before
    }

    /// Upcoming songs as shown in the side panel, hand-queued ones first.
    pub fn upcoming(&self, max: usize) -> (usize, Vec<Arc<Track>>) {
        let rest = self.order.iter().skip(self.pos + 1).map(|&i| &self.items[i]);
        (self.manual.len(), self.manual.iter().chain(rest).take(max).cloned().collect())
    }

    /// Jumps to entry `i` of [`Queue::upcoming`].
    pub fn jump(&mut self, i: usize) -> Option<Arc<Track>> {
        if i < self.manual.len() {
            self.manual.drain(..i);
            self.current = self.manual.pop_front();
        } else {
            let p = self.pos + 1 + i - self.manual.len();
            let item = *self.order.get(p)?;
            self.manual.clear();
            self.pos = p;
            self.current = Some(self.items[item].clone());
        }
        self.current.clone()
    }

    pub fn remove(&mut self, i: usize) {
        if i < self.manual.len() {
            self.manual.remove(i);
        } else {
            let p = self.pos + 1 + i - self.manual.len();
            if p < self.order.len() {
                self.order.remove(p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Kind;

    fn list(names: &str) -> Vec<Arc<Track>> {
        names.chars().map(|c| Arc::new(Track { uri: c.into(), name: c.into(), ..Default::default() })).collect()
    }
    fn n(t: Option<Arc<Track>>) -> String {
        t.map(|t| t.name.clone()).unwrap_or_default()
    }

    #[test]
    fn plays_in_order_and_stops() {
        let mut q = Queue::default();
        assert_eq!(n(q.set(list("abc"), Some(1))), "b");
        assert_eq!(n(q.advance(true)), "c");
        assert_eq!(n(q.advance(true)), "");
        assert_eq!(n(q.back()), "b");
        q.repeat = Repeat::All;
        q.advance(true);
        assert_eq!(n(q.advance(true)), "a");
        assert_eq!(n(q.back()), "c");
    }

    #[test]
    fn repeat_one_only_when_the_song_ends_by_itself() {
        let mut q = Queue::default();
        q.set(list("ab"), Some(0));
        q.repeat = Repeat::One;
        assert_eq!(n(q.advance(true)), "a");
        assert_eq!(n(q.advance(false)), "b");
    }

    #[test]
    fn hand_queued_songs_go_first_and_back_returns() {
        let mut q = Queue::default();
        q.set(list("abc"), Some(0));
        q.enqueue(list("xy"));
        assert_eq!(n(q.peek(true)), "x");
        assert_eq!(n(q.advance(true)), "x");
        assert_eq!(n(q.back()), "a");
        assert_eq!(n(q.advance(false)), "y");
        assert_eq!(n(q.advance(false)), "b");
    }

    #[test]
    fn jump_and_remove_follow_the_visible_list() {
        let mut q = Queue::default();
        q.set(list("abcd"), Some(0));
        q.enqueue(list("xy"));
        q.remove(1); // y
        q.remove(1); // b
        let names: String = q.upcoming(99).1.iter().map(|t| t.name.clone()).collect();
        assert_eq!(names, "xcd");
        assert_eq!(n(q.jump(2)), "d");
        assert_eq!(n(q.jump(5)), "");
    }

    #[test]
    fn shuffle_plays_everything_once_and_can_be_undone() {
        let mut q = Queue::default();
        q.set(list("abcdefgh"), Some(3));
        q.set_shuffle(true);
        let mut seen = vec![n(q.current().cloned())];
        assert_eq!(seen[0], "d");
        while let Some(t) = q.advance(true) {
            seen.push(t.name.clone());
        }
        seen.sort();
        assert_eq!(seen.concat(), "abcdefgh");
        let here = n(q.current().cloned());
        q.set_shuffle(false);
        assert_eq!(n(q.current().cloned()), here);
        assert_eq!(q.order, (0..8).collect::<Vec<_>>());
    }

    #[test]
    fn skips_podcasts() {
        let mut l = list("abc");
        l[1] = Arc::new(Track { uri: "e".into(), kind: Kind::Episode, ..Default::default() });
        let mut q = Queue::default();
        assert_eq!(n(q.set(l, Some(1))), "c");
        assert_eq!(n(q.set(vec![], None)), "");
    }
}
