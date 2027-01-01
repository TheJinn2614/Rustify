//! Play order. Tracks are referred to by their index in the original list.

use std::hash::{BuildHasher, RandomState};

pub struct Queue {
    order: Vec<usize>,
    at: usize,
    shuffled: bool,
    /// How many tracks right after the current one were queued by hand.
    queued: usize,
    /// Length of the original list. Higher indexes were queued by hand.
    listed: usize,
    /// The last track played from the original list, to carry on from after queued ones.
    anchor: usize,
}

impl Queue {
    /// A queue over `len` tracks that begins with `start`, or anywhere if there is none.
    pub fn new(len: usize, start: Option<usize>, shuffled: bool) -> Self {
        let mut queue = Self {
            order: (0..len).collect(),
            at: start.filter(|&start| start < len).unwrap_or(0),
            shuffled,
            queued: 0,
            listed: len,
            anchor: 0,
        };
        if shuffled && start.is_some() && len > 0 {
            queue.set_shuffled(true);
        } else if shuffled {
            shuffle(&mut queue.order);
        }
        queue.anchor = queue.order.get(queue.at).copied().unwrap_or(0);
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
        self.queued += 1;
    }

    /// Adds a track after the others queued by hand, but before the rest of the list.
    pub fn insert_queued(&mut self, track: usize) {
        let at = (self.at + 1 + self.queued).min(self.order.len());
        self.order.insert(at, track);
        self.queued += 1;
    }

    pub fn previous(&self) -> Option<usize> {
        Some(self.order[self.at.checked_sub(1)?])
    }

    pub fn set_current(&mut self, track: usize) {
        if let Some(at) = self.order.iter().position(|&t| t == track) {
            if at >= self.at {
                self.queued = self.queued.saturating_sub(at - self.at);
            } else if self.queued > 0 {
                self.queued += self.at - at;
            }
            self.at = at;
            if track < self.listed {
                self.anchor = track;
            }
        }
    }

    /// Shuffling keeps the current track, then what was queued by hand, and puts all others after
    /// those in random order. Turning it off returns to the original order.
    pub fn set_shuffled(&mut self, shuffled: bool) {
        let current = self.current();
        let queued: Vec<usize> = self.upcoming().iter().take(self.queued).copied().collect();
        self.shuffled = shuffled;
        // Songs queued by hand that already played don't come back.
        self.order = (0..self.listed).filter(|&track| track != current).collect();
        self.at = if shuffled {
            shuffle(&mut self.order);
            0
        } else if current < self.listed {
            current
        } else {
            self.anchor + 1
        };
        self.order.insert(self.at, current);
        self.order.splice(self.at + 1..self.at + 1, queued);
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

    #[test]
    fn queued_tracks_play_in_the_order_added_and_survive_shuffling() {
        let mut queue = Queue::new(4, Some(0), false);
        queue.insert_queued(4);
        queue.insert_queued(5);
        queue.insert_next(6);
        assert_eq!(queue.upcoming(), [6, 4, 5, 1, 2, 3]);

        queue.set_current(6);
        queue.insert_queued(7);
        assert_eq!(queue.upcoming(), [4, 5, 7, 1, 2, 3]);

        queue.set_shuffled(true);
        assert_eq!(queue.upcoming()[..3], [4, 5, 7]);
        assert_eq!(queue.upcoming().len(), 7);
        queue.set_shuffled(false);
        assert_eq!(queue.upcoming(), [4, 5, 7, 1, 2, 3]);
    }
}
