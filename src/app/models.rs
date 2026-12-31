//! Lists for the interface. Rows are made only when they are on screen, and covers load after.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use slint::{Image, Model, ModelNotify, ModelTracker, Rgb8Pixel, SharedPixelBuffer};

use super::catalogue::artist_name;
use super::ui;
use crate::clock;
use crate::covers::{Covers, Size};
use crate::db::Track;

/// Covers held in RAM, about 20 KB each when small and 380 KB when large.
const KEEP_SMALL: usize = 300;
const KEEP_LARGE: usize = 32;

/// `None` is a song without a cover. The number says when it was last used.
type Loaded = HashMap<(i64, Size), (Option<Image>, u64)>;

pub struct CoverStore {
    worker: Covers,
    loaded: RefCell<Loaded>,
    requested: RefCell<HashSet<(i64, Size)>>,
    uses: Cell<u64>,
}

impl CoverStore {
    pub fn new(worker: Covers) -> Self {
        Self {
            worker,
            loaded: RefCell::default(),
            requested: RefCell::default(),
            uses: Cell::new(0),
        }
    }

    pub fn worker(&self) -> &Covers {
        &self.worker
    }

    /// The cover if it is loaded. If not, it is requested and an empty image returned.
    pub fn get(&self, track: &Track, size: Size) -> Image {
        self.uses.set(self.uses.get() + 1);
        if let Some((cover, used)) = self.loaded.borrow_mut().get_mut(&(track.id, size)) {
            *used = self.uses.get();
            return cover.clone().unwrap_or_default();
        }
        if self.requested.borrow_mut().insert((track.id, size)) {
            self.worker.request(track.clone(), size);
        }
        Image::default()
    }

    pub fn arrived(&self, id: i64, size: Size, cover: Option<SharedPixelBuffer<Rgb8Pixel>>) {
        self.requested.borrow_mut().remove(&(id, size));
        let mut loaded = self.loaded.borrow_mut();
        loaded.insert((id, size), (cover.map(Image::from_rgb8), self.uses.get()));

        let keep = match size {
            Size::Small => KEEP_SMALL,
            Size::Large => KEEP_LARGE,
        };
        let same_size = || loaded.iter().filter(|((_, other), _)| *other == size);
        if same_size().count() > keep {
            let oldest = same_size().min_by_key(|(_, (_, used))| *used);
            if let Some(oldest) = oldest.map(|(key, _)| *key) {
                loaded.remove(&oldest);
            }
        }
    }

    pub fn forget(&self) {
        self.loaded.borrow_mut().clear();
    }
}

pub struct SongModel {
    covers: Rc<CoverStore>,
    tracks: RefCell<Arc<Vec<Track>>>,
    rows: RefCell<Vec<usize>>,
    /// Rows are numbered by position, and an empty one at the end clears the player bar.
    is_page: bool,
    notify: ModelNotify,
}

impl SongModel {
    pub fn new(covers: Rc<CoverStore>, is_page: bool) -> Self {
        Self {
            covers,
            tracks: RefCell::default(),
            rows: RefCell::default(),
            is_page,
            notify: ModelNotify::default(),
        }
    }

    pub fn set(&self, tracks: Arc<Vec<Track>>, rows: Vec<usize>) {
        if Arc::ptr_eq(&self.tracks.borrow(), &tracks) && *self.rows.borrow() == rows {
            return;
        }
        self.tracks.replace(tracks);
        self.rows.replace(rows);
        self.notify.reset();
    }

    pub fn indexes(&self) -> Vec<usize> {
        self.rows.borrow().clone()
    }

    /// Swaps in a list where only this track differs, keeping the scroll position.
    pub fn update_track(&self, tracks: Arc<Vec<Track>>, id: i64) {
        self.tracks.replace(tracks);
        self.changed(id);
    }

    pub fn cover_arrived(&self, id: i64) {
        self.changed(id);
    }

    fn changed(&self, id: i64) {
        let matching: Vec<usize> = {
            let (tracks, rows) = (self.tracks.borrow(), self.rows.borrow());
            let is_match = |&(_, &index): &(usize, &usize)| tracks[index].id == id;
            rows.iter()
                .enumerate()
                .filter(is_match)
                .map(|(row, _)| row)
                .collect()
        };
        for row in matching {
            self.notify.row_changed(row);
        }
    }
}

impl Model for SongModel {
    type Data = ui::Song;

    fn row_count(&self) -> usize {
        match self.rows.borrow().len() {
            0 => 0,
            rows => rows + self.is_page as usize,
        }
    }

    fn row_data(&self, row: usize) -> Option<ui::Song> {
        let (tracks, rows) = (self.tracks.borrow(), self.rows.borrow());
        let Some(&index) = rows.get(row) else {
            let is_end = self.is_page && row == rows.len();
            return is_end.then(|| ui::Song {
                id: -1,
                ..Default::default()
            });
        };
        let track = &tracks[index];
        Some(ui::Song {
            id: track.id as i32,
            index: if self.is_page { row } else { index } as i32,
            title: track.title.as_str().into(),
            artist: artist_name(track).into(),
            album: track.album.as_deref().unwrap_or_default().into(),
            length: track
                .duration_ms
                .map_or("-:--".into(), |ms| clock(ms).into()),
            cover: self.covers.get(track, Size::Small),
            liked: track.liked_at.is_some(),
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CardItem {
    pub key: String,
    pub title: String,
    pub subtitle: String,
    pub cover: Option<Track>,
    pub seed: i32,
}

pub struct CardModel {
    covers: Rc<CoverStore>,
    size: Size,
    cards: RefCell<Vec<CardItem>>,
    notify: ModelNotify,
}

impl CardModel {
    pub fn new(covers: Rc<CoverStore>, size: Size) -> Self {
        Self {
            covers,
            size,
            cards: RefCell::default(),
            notify: ModelNotify::default(),
        }
    }

    pub fn set(&self, cards: Vec<CardItem>) {
        if *self.cards.borrow() != cards {
            self.cards.replace(cards);
            self.notify.reset();
        }
    }

    pub fn set_subtitle(&self, key: &str, subtitle: &str) {
        let row = self.cards.borrow().iter().position(|card| card.key == key);
        if let Some(row) = row {
            self.cards.borrow_mut()[row].subtitle = subtitle.into();
            self.notify.row_changed(row);
        }
    }

    pub fn cover_arrived(&self, id: i64) {
        let is_match = |card: &CardItem| card.cover.as_ref().is_some_and(|track| track.id == id);
        for row in 0..self.row_count() {
            let matches = is_match(&self.cards.borrow()[row]);
            if matches {
                self.notify.row_changed(row);
            }
        }
    }
}

impl Model for CardModel {
    type Data = ui::Card;

    fn row_count(&self) -> usize {
        self.cards.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<ui::Card> {
        let cards = self.cards.borrow();
        let card = cards.get(row)?;
        let cover = card
            .cover
            .as_ref()
            .map(|track| self.covers.get(track, self.size));
        Some(ui::Card {
            key: card.key.as_str().into(),
            title: card.title.as_str().into(),
            subtitle: card.subtitle.as_str().into(),
            cover: cover.unwrap_or_default(),
            seed: card.seed,
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
