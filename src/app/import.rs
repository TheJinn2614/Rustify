//! The page that brings a playlist over from Spotify.

use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use slint::{Timer, TimerMode};

use super::online::{sentence, Mark, Row, RowModel};
use super::{ask, send_to_app, ui, with_app, App};
use crate::clock;
use crate::download::{Job, Known, Step};
use crate::import::{self, Found, Song, Upload};
use crate::ytdlp::Site;

/// Songs looked up by one run of yt-dlp, and how many of those run at once.
const BATCH: usize = 6;
const AT_ONCE: usize = 2;
const RETRY_CONNECTION: Duration = Duration::from_secs(60);
/// How far apart a song's own length and a file's may be for it to be the same, in seconds.
const SAME_LENGTH: f64 = 2.5;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Stage {
    /// It was in the library all along.
    Have(i64),
    /// To be looked for there.
    Search(Site),
    /// By the name of the upload.
    Downloading(String),
    Done(i64),
    /// Nothing certain was found, but there are options.
    Check,
    Missing(String),
}

#[derive(Debug, Serialize, Deserialize)]
struct Item {
    song: Song,
    stage: Stage,
    /// Certain finds that weren't tried yet.
    certain: Vec<Upload>,
    options: Vec<Upload>,
}

impl Item {
    fn is_pending(&self) -> bool {
        matches!(self.stage, Stage::Search(_) | Stage::Downloading(_))
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Import {
    name: String,
    /// The playlist it goes into, and the position of its first song. Missing until started.
    playlist: Option<(i64, i64)>,
    items: Vec<Item>,
    #[serde(skip)]
    searching: HashSet<usize>,
    #[serde(skip)]
    searches: usize,
    /// Why searching rests for a moment.
    #[serde(skip)]
    trouble: Option<String>,
}

/// What the page needs besides the import itself.
pub struct Importer {
    pub import: Option<Import>,
    rows: Rc<RowModel>,
    /// What each row stands for: a song, or one of its options.
    lines: Vec<(usize, Option<usize>)>,
    stop: Arc<AtomicBool>,
    /// Tells answers for this import from late ones for the last.
    number: u64,
    retry: Timer,
}

impl Importer {
    pub fn new(rows: Rc<RowModel>) -> Self {
        Self {
            import: None,
            rows,
            lines: Vec::new(),
            stop: Arc::default(),
            number: 0,
            retry: Timer::default(),
        }
    }

    pub fn shut_down(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl App {
    pub(super) fn start_importer(&mut self) {
        self.state()
            .set_import_rows(self.importer.rows.clone().into());
        let saved = std::fs::read_to_string(self.data.join("import.json")).ok();
        self.importer.import = saved.and_then(|text| serde_json::from_str(&text).ok());
        // Downloads that got lost are looked for again.
        if let Some(import) = &mut self.importer.import {
            for item in &mut import.items {
                if let Stage::Downloading(source) = &item.stage {
                    if !self.online.is_downloading(source) {
                        item.stage = Stage::Search(Site::SoundCloud);
                    }
                }
            }
        }
        self.search_for_import();
        self.show_import();
    }

    pub(super) fn save_import(&self) {
        let path = self.data.join("import.json");
        let _ = match &self.importer.import {
            None => std::fs::remove_file(path),
            Some(import) => {
                let text = serde_json::to_string(import).unwrap_or_default();
                let temporary = path.with_extension("tmp");
                std::fs::write(&temporary, text).and_then(|()| std::fs::rename(temporary, path))
            }
        };
    }

    /// Opens the page, after asking for a file if there is nothing on it.
    pub(super) fn open_import(&mut self) {
        if self.importer.import.is_some() {
            self.open("import");
            return;
        }
        let dialog = rfd::FileDialog::new()
            .set_title("Pick the playlist you saved with Exportify")
            .add_filter("Playlists", &["csv"]);
        ask(
            move || dialog.pick_file(),
            |app, path| app.read_import(&path),
        );
    }

    pub(super) fn read_import(&mut self, path: &Path) {
        let songs = std::fs::read(path)
            .map_err(anyhow::Error::from)
            .and_then(|text| import::read(&String::from_utf8_lossy(&text)));
        let songs = match songs {
            Ok(songs) => songs,
            Err(error) => {
                self.toast(&format!("Could not read that: {error:#}"));
                return;
            }
        };
        let items = songs.into_iter().map(|song| {
            let stage = match self.in_library(&song) {
                Some(track) => Stage::Have(track),
                None => Stage::Search(Site::SoundCloud),
            };
            Item {
                song,
                stage,
                certain: Vec::new(),
                options: Vec::new(),
            }
        });
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let import = Import {
            name: name.replace('_', " ").trim().into(),
            playlist: None,
            items: items.collect(),
            searching: HashSet::new(),
            searches: 0,
            trouble: None,
        };
        let state = self.state();
        state.set_import_name(import.name.as_str().into());
        state.set_import_filter(ui::ImportFilter::All);
        self.importer.import = Some(import);
        self.open("import");
        self.show_import();
        self.save_soon();
    }

    fn in_library(&self, song: &Song) -> Option<i64> {
        let track = self
            .catalogue
            .find_same("", &song.title, &song.artist(), song.length)?;
        let length = self.catalogue.get(track)?.duration_ms;
        let off = length
            .zip(song.length)
            .map_or(0.0, |(a, b)| (a as f64 / 1000.0 - b).abs());
        // Another version of a song on Spotify doesn't count.
        (song.local || off <= SAME_LENGTH).then_some(track)
    }

    /// Makes the playlist and starts looking.
    pub(super) fn begin_import(&mut self) {
        if !self.can_download() {
            return;
        }
        let name = self.state().get_import_name().trim().to_string();
        let Some(import) = &mut self.importer.import else {
            return;
        };
        if import.playlist.is_some() {
            return;
        }
        if !name.is_empty() {
            import.name = name;
        }
        let mut playlists = self.catalogue.playlists().iter();
        let playlist = match playlists.find(|playlist| playlist.name == import.name) {
            Some(playlist) => Ok(playlist.id),
            None => self.library.create_playlist(&import.name),
        };
        let place = playlist.and_then(|id| Ok((id, self.library.playlist_end(id)?)));
        let result = place.and_then(|(id, first)| {
            import.playlist = Some((id, first));
            for (at, item) in import.items.iter().enumerate() {
                if let Stage::Have(track) = item.stage {
                    self.library
                        .place_in_playlist(id, track, first + at as i64)?;
                }
            }
            Ok(())
        });
        self.playlists_changed(result);
        self.search_for_import();
        self.show_import();
        self.save_soon();
    }

    /// Keeps searches going as long as there is something to look for.
    fn search_for_import(&mut self) {
        let number = self.importer.number;
        let stop = self.importer.stop.clone();
        let Some(import) = &mut self.importer.import else {
            return;
        };
        if import.playlist.is_none() || import.trouble.is_some() {
            return;
        }
        while import.searches < AT_ONCE {
            let waiting = |at: &usize| !import.searching.contains(at);
            let site = |at: &usize| match import.items[*at].stage {
                Stage::Search(site) => Some(site),
                _ => None,
            };
            let all = 0..import.items.len();
            let mut open = all.filter(waiting).filter(|at| site(at).is_some());
            let Some(first) = open.next() else {
                break;
            };
            let here = site(&first);
            let batch: Vec<usize> = std::iter::once(first)
                .chain(open.filter(|at| site(at) == here))
                .take(BATCH)
                .collect();
            let site = here.unwrap_or(Site::SoundCloud);
            let songs: Vec<Song> = batch
                .iter()
                .map(|&at| import.items[at].song.clone())
                .collect();
            import.searching.extend(&batch);
            import.searches += 1;
            let stop = stop.clone();
            std::thread::spawn(move || {
                let found = import::find(site, &songs, &stop);
                send_to_app(move |app| {
                    if app.importer.number == number {
                        app.import_searched(site, batch, found);
                    }
                });
            });
        }
    }

    fn import_searched(&mut self, site: Site, batch: Vec<usize>, found: Result<Vec<Found>>) {
        let Some(import) = &mut self.importer.import else {
            return;
        };
        import.searches -= 1;
        for at in &batch {
            import.searching.remove(at);
        }
        match found {
            Ok(found) => {
                for (&at, found) in batch.iter().zip(found) {
                    let item = &mut import.items[at];
                    let mut all = Found {
                        certain: std::mem::take(&mut item.certain),
                        options: std::mem::take(&mut item.options),
                    };
                    all.add(found);
                    item.certain = all.certain;
                    item.options = all.options;
                }
                for at in batch {
                    self.import_next(at, Some(site), "nothing like it on SoundCloud or YouTube");
                }
            }
            Err(error) => {
                import.trouble = Some(format!("{error:#}"));
                let again = || {
                    with_app(|app| {
                        if let Some(import) = &mut app.importer.import {
                            import.trouble = None;
                        }
                        app.search_for_import();
                        app.show_import();
                    })
                };
                self.importer
                    .retry
                    .start(TimerMode::SingleShot, RETRY_CONNECTION, again);
            }
        }
        self.search_for_import();
        self.import_changed();
    }

    /// Downloads a song's next certain find, or else moves it on. `searched` is where it was
    /// looked for last, and `why` is the reason in case this was the end of it.
    fn import_next(&mut self, at: usize, searched: Option<Site>, why: &str) {
        let Some(import) = &mut self.importer.import else {
            return;
        };
        let item = &mut import.items[at];
        if !item.certain.is_empty() {
            let upload = item.certain.remove(0);
            self.import_download(at, upload, true);
        } else if searched == Some(Site::SoundCloud) {
            item.stage = Stage::Search(Site::YouTube);
        } else if item.options.is_empty() {
            item.stage = Stage::Missing(why.into());
        } else {
            item.stage = Stage::Check;
        }
    }

    /// `certain` is false for an upload the user picked, whose length may be another.
    fn import_download(&mut self, at: usize, upload: Upload, certain: bool) {
        let Some(import) = &mut self.importer.import else {
            return;
        };
        let Some((playlist, first)) = import.playlist else {
            return;
        };
        let item = &mut import.items[at];
        item.stage = Stage::Downloading(upload.source.clone());
        let song = &item.song;
        let job = Job {
            id: 0,
            link: upload.link,
            source: upload.source,
            title: song.title.clone(),
            artist: song.artist(),
            picture: song.cover.clone().or(upload.picture),
            playlist: Some((playlist, first + at as i64)),
            known: Some(Known {
                album: song.album.clone(),
                cover: song.cover.clone(),
                length: song.length.filter(|_| certain),
            }),
            failed: None,
        };
        self.start_download(job);
    }

    /// Told about every download that is over. Returns whether it was one of the import's.
    pub(super) fn import_download_over(&mut self, source: &str, step: &Step) -> bool {
        let Some(import) = &mut self.importer.import else {
            return false;
        };
        let ours = |item: &Item| matches!(&item.stage, Stage::Downloading(s) if s == source);
        let Some(at) = import.items.iter().position(ours) else {
            return false;
        };
        match step {
            Step::Done(track) => import.items[at].stage = Stage::Done(*track),
            Step::Failed(why) => {
                let from = source.starts_with(Site::SoundCloud.name());
                let was_picked = {
                    let options = &import.items[at].options;
                    options.iter().any(|option| option.source == source)
                };
                // A find on SoundCloud that didn't work out leaves YouTube to try.
                let searched = (from && !was_picked).then_some(Site::SoundCloud);
                import.items[at].options.retain(|o| o.source != source);
                self.import_next(at, searched, why);
                self.search_for_import();
            }
            _ => {}
        }
        self.import_changed();
        true
    }

    /// Downloads may have been cancelled in their panel.
    pub(super) fn import_lost_downloads(&mut self) {
        let Some(import) = &mut self.importer.import else {
            return;
        };
        let mut any = false;
        for item in &mut import.items {
            if let Stage::Downloading(source) = &item.stage {
                if !self.online.is_downloading(source) {
                    item.stage = Stage::Missing("you cancelled it".into());
                    any = true;
                }
            }
        }
        if any {
            self.import_changed();
        }
    }

    /// Uses the upload the user picked.
    pub(super) fn pick_option(&mut self, row: usize) {
        let Some(&(at, Some(option))) = self.importer.lines.get(row) else {
            return;
        };
        let import = self.importer.import.as_ref();
        let upload = import.and_then(|import| import.items[at].options.get(option));
        if let Some(upload) = upload.cloned() {
            self.import_download(at, upload, false);
            self.import_changed();
        }
    }

    /// Opens an option in the browser, to hear whether it is the right one.
    pub(super) fn hear_option(&self, row: usize) {
        let Some(&(at, Some(option))) = self.importer.lines.get(row) else {
            return;
        };
        let import = self.importer.import.as_ref();
        if let Some(upload) = import.and_then(|import| import.items[at].options.get(option)) {
            let opened = std::process::Command::new("explorer")
                .arg(&upload.link)
                .spawn();
            if opened.is_err() {
                self.toast("Could not open your browser");
            }
        }
    }

    /// Looks for everything that wasn't found once more.
    pub(super) fn retry_missing(&mut self) {
        if let Some(import) = &mut self.importer.import {
            for item in &mut import.items {
                if matches!(item.stage, Stage::Missing(_)) {
                    item.stage = Stage::Search(Site::SoundCloud);
                    item.certain.clear();
                    item.options.clear();
                }
            }
        }
        self.state().set_import_filter(ui::ImportFilter::All);
        self.search_for_import();
        self.import_changed();
    }

    /// Puts the import away. What is downloaded stays, and so does the playlist.
    pub(super) fn close_import(&mut self) {
        self.importer.stop.store(true, Ordering::Relaxed);
        self.importer.stop = Arc::default();
        self.importer.number += 1;
        self.importer.retry.stop();
        let import = self.importer.import.take();
        let items = import.iter().flat_map(|import| &import.items);
        let sources = items.filter_map(|item| match &item.stage {
            Stage::Downloading(source) => Some(source.clone()),
            _ => None,
        });
        for source in sources.collect::<Vec<_>>() {
            self.cancel_source(&source);
        }
        self.show_import();
        self.forget_page("import");
        self.save_soon();
        if let Some((playlist, _)) = import.and_then(|import| import.playlist) {
            self.open(&format!("playlist:{playlist}"));
        }
    }

    fn import_changed(&mut self) {
        self.show_downloads();
        self.show_import();
        self.save_soon();
        let Some(import) = &self.importer.import else {
            return;
        };
        let pending = import.items.iter().any(Item::is_pending);
        if !pending && self.state().get_import_busy() {
            self.state().set_import_busy(false);
            let count = |wanted: fn(&Stage) -> bool| {
                let items = import.items.iter();
                items.filter(|item| wanted(&item.stage)).count()
            };
            let mut message = format!(
                "{} is ready, {} downloaded",
                import.name,
                crate::count(count(|stage| matches!(stage, Stage::Done(_))))
            );
            let check = count(|stage| matches!(stage, Stage::Check));
            if check > 0 {
                message += &format!(", {check} to check");
            }
            let missing = count(|stage| matches!(stage, Stage::Missing(_)));
            if missing > 0 {
                message += &format!(", {missing} not found");
            }
            self.toast(&message);
        } else if pending {
            self.state().set_import_busy(true);
        }
    }

    pub(super) fn show_import(&mut self) {
        let state = self.state();
        let Some(import) = &self.importer.import else {
            state.set_has_import(false);
            state.set_import_busy(false);
            self.importer.lines.clear();
            self.importer.rows.set(Vec::new());
            return;
        };
        let started = import.playlist.is_some();
        let total = import.items.len();
        let count = |wanted: fn(&Stage) -> bool| {
            let items = import.items.iter();
            items.filter(|item| wanted(&item.stage)).count()
        };
        let have = count(|stage| matches!(stage, Stage::Have(_)));
        let done = count(|stage| matches!(stage, Stage::Done(_)));
        let check = count(|stage| matches!(stage, Stage::Check));
        let missing = count(|stage| matches!(stage, Stage::Missing(_)));
        let wanted = total - have;
        let settled = done + check + missing;
        let pending = started && settled < wanted;
        state.set_has_import(true);
        state.set_import_started(started);
        if started {
            state.set_import_name(import.name.as_str().into());
        }
        state.set_import_total(total as i32);
        state.set_import_check(check as i32);
        state.set_import_missing(missing as i32);
        state.set_import_wanted(wanted as i32);
        state.set_import_progress(settled as f32 / wanted.max(1) as f32);
        state.set_import_pending(pending);
        state.set_import_note(match (&import.trouble, started) {
            (Some(why), _) => sentence(&format!("{why}. Trying again in a minute")),
            (None, false) => {
                format!("{total} songs. You have {have} of them, {wanted} to find").into()
            }
            (None, true) if pending => {
                format!("{done} downloaded, {} to go", wanted - settled).into()
            }
            (None, true) => format!("{done} downloaded, {have} you already had").into(),
        });

        let filter = state.get_import_filter();
        let mut lines = Vec::new();
        for (at, item) in import.items.iter().enumerate() {
            let shown = match filter {
                ui::ImportFilter::All => true,
                ui::ImportFilter::Check => item.stage == Stage::Check,
                ui::ImportFilter::Missing => matches!(item.stage, Stage::Missing(_)),
            };
            if shown {
                lines.push((at, None));
                if filter == ui::ImportFilter::Check {
                    lines.extend((0..item.options.len()).map(|option| (at, Some(option))));
                }
            }
        }
        let length = |seconds: Option<f64>| {
            let text = seconds.map(|seconds| clock((seconds * 1000.0).round() as i64));
            text.unwrap_or_default()
        };
        let rows = lines.iter().map(|&(at, option)| {
            let item = &import.items[at];
            if let Some(upload) = option.and_then(|option| item.options.get(option)) {
                return Row {
                    source: upload.source.clone(),
                    title: upload.title.clone(),
                    artist: upload.by.clone(),
                    detail: format!("{}  ·  {}", upload.site.name(), length(upload.length)),
                    picture: upload.picture.clone(),
                    mark: Mark::Option,
                };
            }
            let (mark, note) = match &item.stage {
                Stage::Have(track) | Stage::Done(track) => (Mark::Owned(*track), None),
                Stage::Search(_) if import.searching.contains(&at) => {
                    (Mark::Info, Some("Searching".into()))
                }
                Stage::Search(_) if started => (Mark::Info, Some("Waiting".into())),
                Stage::Search(_) => (Mark::Info, Some("To find".into())),
                Stage::Downloading(source) => match self.online.step_of(source) {
                    Some(step) => (Mark::Busy(step), None),
                    None => (Mark::Busy(Step::Waiting), None),
                },
                Stage::Check => (Mark::Info, Some("Check this".into())),
                Stage::Missing(why) => (Mark::Info, Some(sentence(why).to_string())),
            };
            let length = length(item.song.length);
            Row {
                source: format!("import:{}:{}", item.song.title, item.song.artist()),
                title: item.song.title.clone(),
                artist: item.song.artist(),
                detail: match note {
                    Some(note) => format!("{note}  ·  {length}"),
                    None => length,
                },
                picture: item.song.cover.clone(),
                mark,
            }
        });
        let rows = rows.collect();
        self.importer.rows.set(rows);
        self.importer.lines = lines;
    }
}
