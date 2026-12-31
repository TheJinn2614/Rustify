//! Play order. Tracks are referred to by their index in the original list.

use std::hash::{BuildHasher, RandomState};

pub struct Queue {
    order: Vec<usize>,
    at: usize,
    shuffled: bool,
}

impl Queue {
    /// A queue over `len` tracks that begins with `start`, or anywhere if there is none.
    pub fn new(len: usize, start: Option<usize>, shuffled: bool) -> Self {
        let mut queue = Self {
            order: (0..len).collect(),
            at: start.filter(|&start| start < len).unwrap_or(0),
            shuffled,
        };
        if shuffled && start.is_some() && len > 0 {
            queue.set_shuffled(true);
        } else if shuffled {
            shuffle(&mut queue.order);
        }
        queue
    }

    pub fn is_shuffled(&self) -> bool {
        self.shuffled
    }

    pub fn current(&self) -> usize {
        self.order[self.at]
    }

    pub fn next(&self) -> Option<usize> {
        self.order.get(self.at + 1).copied()
    }

    pub fn first(&self) -> Option<usize> {
        self.order.first().copied()
    }

    /// What plays after the current track.
    pub fn upcoming(&self) -> &[usize] {
        self.order.get(self.at + 1..).unwrap_or_default()
    }

    /// Adds a track that was just appended to the list, right after the current one.
    pub fn insert_next(&mut self, track: usize) {
        let at = (self.at + 1).min(self.order.len());
        self.order.insert(at, track);
    }

    pub fn previous(&self) -> Option<usize> {
        Some(self.order[self.at.checked_sub(1)?])
    }

    pub fn set_current(&mut self, track: usize) {
        if let Some(at) = self.order.iter().position(|&t| t == track) {
            self.at = at;
        }
    }

    /// Shuffling keeps the current track and puts all others after it in random order.
    /// Turning it off returns to the original order from the current track.
    pub fn set_shuffled(&mut self, shuffled: bool) {
        let current = self.current();
        self.shuffled = shuffled;
        self.order.sort_unstable();
        if shuffled {
            self.order.swap(0, current);
            shuffle(&mut self.order[1..]);
            self.at = 0;
        } else {
            self.at = current;
        }
    }
}

/// Fisher-Yates, seeded from the randomness std already collects for hash maps.
fn shuffle(items: &mut [usize]) {
    let random = RandomState::new();
    for i in (1..items.len()).rev() {
        let pick = random.hash_one(i) % (i as u64 + 1);
        items.swap(i, pick as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_in_order() {
        let mut queue = Queue::new(3, None, false);
        assert_eq!((queue.previous(), queue.next()), (None, Some(1)));
        queue.set_current(2);
        assert_eq!((queue.previous(), queue.next()), (Some(1), None));
    }

    #[test]
    fn shuffle_keeps_current_and_every_track() {
        let mut queue = Queue::new(200, None, false);
        queue.set_current(42);
        queue.set_shuffled(true);
        assert_eq!((queue.current(), queue.previous()), (42, None));
        let mut order = queue.order.clone();
        assert!(!order.is_sorted());
        order.sort_unstable();
        assert_eq!(order, (0..200).collect::<Vec<_>>());

        queue.set_current(queue.order[7]);
        let current = queue.current();
        queue.set_shuffled(false);
        assert_eq!(queue.current(), current);
        assert!(queue.order.is_sorted());
    }

    #[test]
    fn starts_where_asked_and_takes_insertions() {
        let mut queue = Queue::new(5, Some(3), false);
        assert_eq!((queue.current(), queue.upcoming()), (3, &[4][..]));
        queue.insert_next(5);
        assert_eq!(queue.upcoming(), [5, 4]);

        let queue = Queue::new(5, Some(3), true);
        assert_eq!((queue.current(), queue.upcoming().len()), (3, 4));
    }
}
