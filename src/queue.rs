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
    /// What is left of the original list, in its order, without what the user took out.
    list: Vec<usize>,
    /// The user emptied it, so it ends instead of starting over.
    cleared: bool,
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
            list: (0..len).collect(),
            cleared: false,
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

    /// Where to start over when repeating.
    pub fn first(&self) -> Option<usize> {
        self.order.first().copied().filter(|_| !self.cleared)
    }

    /// What plays after the current track.
    pub fn upcoming(&self) -> &[usize] {
        self.order.get(self.at + 1..).unwrap_or_default()
    }

    /// How many of the upcoming tracks were queued by hand. They come first.
    pub fn queued(&self) -> usize {
        self.queued
    }

    pub fn is_queued_by_hand(&self, track: usize) -> bool {
        track >= self.listed
    }

    /// Takes everything after the current track out.
    pub fn clear(&mut self) {
        self.order.truncate(self.at + 1);
        self.queued = 0;
        self.list.clear();
        self.cleared = true;
    }

    /// Takes an upcoming track out.
    pub fn remove(&mut self, track: usize) {
        if let Some(place) = self.upcoming().iter().position(|&t| t == track) {
            self.order.remove(self.at + 1 + place);
            self.list.retain(|&t| t != track);
            if place < self.queued {
                self.queued -= 1;
            }
        }
    }

    /// Moves an upcoming track to just after another, or to the front of its part without one.
    /// `queued` says whether it lands among those queued by hand or in the rest of the list.
    pub fn move_after(&mut self, track: usize, after: Option<usize>, queued: bool) {
        let Some(from) = self.upcoming().iter().position(|&t| t == track) else {
            return;
        };
        self.order.remove(self.at + 1 + from);
        if from < self.queued {
            self.queued -= 1;
        }
        let after = after.and_then(|after| self.upcoming().iter().position(|&t| t == after));
        let to = after.map_or(0, |place| place + 1);
        let to = if queued {
            self.queued += 1;
            to.min(self.queued - 1)
        } else {
            to.max(self.queued)
        };
        self.order.insert(self.at + 1 + to, track);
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
            } else {
                // Going back to before one queued by hand puts it back in the queue.
                let passed = &self.order[at + 1..=self.at];
                let last = passed.iter().rposition(|&t| t >= self.listed);
                self.queued = last.map_or(0, |last| last + 1);
            }
            self.at = at;
            if !self.is_queued_by_hand(track) {
                self.anchor = track;
            }
        }
    }

    /// Shuffling keeps the current track, then what was queued by hand, and puts all others after
    /// those in random order. Turning it off returns to the original order.
    pub fn set_shuffled(&mut self, shuffled: bool) {
        let current = self.current();
        let (front, rest) = self.upcoming().split_at(self.queued);
        let by_hand = rest.iter().filter(|&&t| self.is_queued_by_hand(t));
        let queued: Vec<usize> = front.iter().chain(by_hand).copied().collect();
        self.queued = queued.len();
        self.shuffled = shuffled;
        // Songs queued by hand that already played don't come back.
        let others = self.list.iter().copied();
        self.order = others
            .filter(|track| *track != current && !queued.contains(track))
            .collect();
        self.at = if shuffled {
            shuffle(&mut self.order);
            0
        } else if self.is_queued_by_hand(current) {
            self.order.partition_point(|&track| track <= self.anchor)
        } else {
            self.order.partition_point(|&track| track < current)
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
    fn can_be_rearranged_and_cleared() {
        let mut queue = Queue::new(6, Some(1), false);
        queue.insert_queued(6);
        queue.insert_queued(7);
        assert_eq!(
            (queue.upcoming(), queue.queued()),
            (&[6, 7, 2, 3, 4, 5][..], 2)
        );

        queue.move_after(5, Some(2), false);
        assert_eq!(queue.upcoming(), [6, 7, 2, 5, 3, 4]);
        queue.move_after(3, None, true);
        assert_eq!(
            (queue.upcoming(), queue.queued()),
            (&[3, 6, 7, 2, 5, 4][..], 3)
        );
        queue.move_after(6, None, false);
        assert_eq!(
            (queue.upcoming(), queue.queued()),
            (&[3, 7, 6, 2, 5, 4][..], 2)
        );
        queue.move_after(6, Some(4), false);
        assert_eq!(queue.upcoming(), [3, 7, 2, 5, 4, 6]);

        queue.remove(7);
        queue.remove(2);
        assert_eq!((queue.upcoming(), queue.queued()), (&[3, 5, 4, 6][..], 1));
        // Back in order, with nothing twice, lost or returned from the dead.
        queue.set_shuffled(true);
        queue.set_shuffled(false);
        assert_eq!((queue.upcoming(), queue.queued()), (&[3, 6, 4, 5][..], 2));

        queue.clear();
        assert_eq!((queue.next(), queue.first()), (None, None));
        queue.set_shuffled(true);
        assert_eq!((queue.current(), queue.upcoming().len()), (1, 0));
        queue.insert_queued(8);
        assert_eq!(queue.next(), Some(8));
    }

    #[test]
    fn going_back_before_a_queued_track_keeps_it_queued() {
        let mut queue = Queue::new(3, Some(0), false);
        queue.insert_queued(3);
        queue.set_current(3);
        assert_eq!(queue.queued(), 0);
        queue.set_current(0);
        assert_eq!((queue.upcoming(), queue.queued()), (&[3, 1, 2][..], 1));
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
