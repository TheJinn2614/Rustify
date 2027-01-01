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
use crate::covers::{Covers, Key, Size, Subject};
use crate::db::Track;

/// Covers held in RAM, about 20 KB each when small and 380 KB when large.
const KEEP_SMALL: usize = 300;
const KEEP_LARGE: usize = 32;

/// `None` is a song without a cover. The number says when it was last used.
type Loaded = HashMap<(Key, Size), (Option<Image>, u64)>;

pub enum Cover {
    Ready(Image),
    Loading,
    None,
}

pub struct CoverStore {
    worker: Covers,
    loaded: RefCell<Loaded>,
    requested: RefCell<HashSet<(Key, Size)>>,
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

    /// Starts loading the cover if it isn't there yet.
    fn look(&self, subject: Subject, size: Size) -> Cover {
        self.uses.set(self.uses.get() + 1);
        let key = (subject.key(), size);
        if let Some((cover, used)) = self.loaded.borrow_mut().get_mut(&key) {
            *used = self.uses.get();
            return cover.clone().map_or(Cover::None, Cover::Ready);
        }
        if self.requested.borrow_mut().insert(key) {
            self.worker.request(subject, size);
        }
        Cover::Loading
    }

    /// A song's cover, or an empty image while there is none.
    pub fn get(&self, track: &Track, size: Size) -> Image {
        match self.look(Subject::Song(Box::new(track.clone())), size) {
            Cover::Ready(cover) => cover,
            Cover::Loading | Cover::None => Image::default(),
        }
    }

    /// The artist's picture if this is one, or else the first cover among the songs.
    pub fn first<'a>(
        &self,
        artist: Option<&str>,
        songs: impl Iterator<Item = &'a Track>,
        size: Size,
    ) -> Image {
        let artist = artist.map(|name| Subject::Artist(name.into()));
        let songs = songs.map(|track| Subject::Song(Box::new(track.clone())));
        for subject in artist.into_iter().chain(songs) {
            match self.look(subject, size) {
                Cover::Ready(cover) => return cover,
                Cover::Loading => break,
                Cover::None => {}
            }
        }
        Image::default()
    }

    pub fn arrived(&self, key: Key, size: Size, cover: Option<SharedPixelBuffer<Rgb8Pixel>>) {
        let key = (key, size);
        self.requested.borrow_mut().remove(&key);
        let mut loaded = self.loaded.borrow_mut();
        loaded.insert(key, (cover.map(Image::from_rgb8), self.uses.get()));

        let keep = match size {
            Size::Small => KEEP_SMALL,
            Size::Large => KEEP_LARGE,
        };
        // Remembering that a song has none costs nothing, so those stay.
        let same_size = || {
            let entries = loaded.iter();
            entries.filter(|((_, other), (cover, _))| *other == size && cover.is_some())
        };
        if same_size().count() > keep {
            let oldest = same_size().min_by_key(|(_, (_, used))| *used);
            if let Some(oldest) = oldest.map(|(key, _)| key.clone()) {
                loaded.remove(&oldest);
            }
        }
    }

    pub fn forget(&self) {
        self.loaded.borrow_mut().clear();
    }

    /// Forgets one cover, so it is loaded again when next needed.
    pub fn forget_one(&self, key: &Key) {
        self.loaded
            .borrow_mut()
            .retain(|(other, _), _| other != key);
    }
}

pub struct SongModel {
    covers: Rc<CoverStore>,
    tracks: RefCell<Arc<Vec<Track>>>,
    rows: RefCell<Vec<usize>>,
    /// Rows are numbered by position, and an empty one at the end clears the player bar.
    is_page: bool,
    /// Selected songs, by ID.
    selected: RefCell<HashSet<i64>>,
    /// The song a shift-click selects from.
    anchor: Cell<Option<i64>>,
    notify: ModelNotify,
}

impl SongModel {
    pub fn new(covers: Rc<CoverStore>, is_page: bool) -> Self {
        Self {
            covers,
            tracks: RefCell::default(),
            rows: RefCell::default(),
            is_page,
            selected: RefCell::default(),
            anchor: Cell::default(),
            notify: ModelNotify::default(),
        }
    }

    /// Returns whether the list is different now.
    pub fn set(&self, tracks: Arc<Vec<Track>>, rows: Vec<usize>) -> bool {
        if Arc::ptr_eq(&self.tracks.borrow(), &tracks) && *self.rows.borrow() == rows {
            return false;
        }
        self.tracks.replace(tracks);
        self.rows.replace(rows);
        let here: HashSet<i64> = self.ids().into_iter().collect();
        self.selected.borrow_mut().retain(|id| here.contains(id));
        self.notify.reset();
        true
    }

    /// The songs on the page, top to bottom.
    fn ids(&self) -> Vec<i64> {
        let (tracks, rows) = (self.tracks.borrow(), self.rows.borrow());
        rows.iter().map(|&index| tracks[index].id).collect()
    }

    /// The selected songs, top to bottom.
    pub fn selection(&self) -> Vec<i64> {
        let selected = self.selected.borrow();
        let mut ids = self.ids();
        ids.retain(|id| selected.contains(id));
        ids
    }

    /// Selects the way file lists do: a plain click picks one row, `toggle` adds or drops one,
    /// and `range` picks everything from the last clicked row to this one.
    pub fn click(&self, row: usize, toggle: bool, range: bool) {
        let ids = self.ids();
        let Some(&id) = ids.get(row) else {
            return;
        };
        let anchor = self.anchor.get().filter(|_| range);
        let anchor = anchor.and_then(|anchor| ids.iter().position(|&id| id == anchor));
        let mut selected = self.selected.borrow().clone();
        if !toggle {
            selected.clear();
        }
        match anchor {
            Some(from) => selected.extend(&ids[from.min(row)..=from.max(row)]),
            None => {
                self.anchor.set(Some(id));
                if !selected.insert(id) && toggle {
                    selected.remove(&id);
                }
            }
        }
        self.select(selected);
    }

    pub fn select_all(&self) {
        self.select(self.ids().into_iter().collect());
    }

    pub fn select_none(&self) {
        self.anchor.set(None);
        self.select(HashSet::new());
    }

    fn select(&self, selected: HashSet<i64>) {
        let old = self.selected.replace(selected);
        let changed: Vec<usize> = {
            let new = self.selected.borrow();
            let ids = self.ids().into_iter().enumerate();
            ids.filter(|(_, id)| old.contains(id) != new.contains(id))
                .map(|(row, _)| row)
                .collect()
        };
        for row in changed {
            self.notify.row_changed(row);
        }
    }

    pub fn indexes(&self) -> Vec<usize> {
        self.rows.borrow().clone()
    }

    /// The song with this index in the underlying list, whichever row it is in.
    pub fn track_at(&self, index: usize) -> Option<Track> {
        self.tracks.borrow().get(index).cloned()
    }

    /// Swaps in a list where only this track differs, keeping the scroll position.
    pub fn update_track(&self, tracks: Arc<Vec<Track>>, id: i64) {
        self.tracks.replace(tracks);
        self.changed(id);
    }

    pub fn cover_arrived(&self, key: &Key) {
        if let Key::Song(id) = key {
            self.changed(*id);
        }
    }

    /// Every cover may look different now.
    pub fn covers_changed(&self) {
        self.notify.reset();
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
            selected: self.selected.borrow().contains(&track.id),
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
    pub seed: i32,
    /// Set for artists, who may have a picture of their own.
    pub artist: Option<String>,
    /// Songs to take the cover from, as indexes, best first.
    pub songs: Vec<usize>,
}

pub struct CardModel {
    covers: Rc<CoverStore>,
    size: Size,
    tracks: RefCell<Arc<Vec<Track>>>,
    cards: RefCell<Vec<CardItem>>,
    notify: ModelNotify,
}

impl CardModel {
    pub fn new(covers: Rc<CoverStore>, size: Size) -> Self {
        Self {
            covers,
            size,
            tracks: RefCell::default(),
            cards: RefCell::default(),
            notify: ModelNotify::default(),
        }
    }

    pub fn set(&self, tracks: &Arc<Vec<Track>>, cards: Vec<CardItem>) {
        self.tracks.replace(tracks.clone());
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

    pub fn cover_arrived(&self, key: &Key) {
        let matching: Vec<usize> = {
            let (tracks, cards) = (self.tracks.borrow(), self.cards.borrow());
            let is_match = |card: &CardItem| match key {
                Key::Song(id) => card.songs.iter().any(|&index| tracks[index].id == *id),
                Key::Artist(name) => {
                    let artist = card.artist.as_ref();
                    artist.is_some_and(|artist| artist.to_lowercase() == *name)
                }
            };
            (0..cards.len())
                .filter(|&row| is_match(&cards[row]))
                .collect()
        };
        for row in matching {
            self.notify.row_changed(row);
        }
    }

    pub fn covers_changed(&self) {
        self.notify.reset();
    }
}

impl Model for CardModel {
    type Data = ui::Card;

    fn row_count(&self) -> usize {
        self.cards.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<ui::Card> {
        let (tracks, cards) = (self.tracks.borrow(), self.cards.borrow());
        let card = cards.get(row)?;
        let songs = card.songs.iter().map(|&index| &tracks[index]);
        Some(ui::Card {
            key: card.key.as_str().into(),
            title: card.title.as_str().into(),
            subtitle: card.subtitle.as_str().into(),
            cover: self.covers.first(card.artist.as_deref(), songs, self.size),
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
