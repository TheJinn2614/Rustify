//! The online half of the search page, and the downloads panel.

use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;

use anyhow::Result;
use slint::{Image, Model, ModelNotify, ModelTracker, Rgb8Pixel, SharedPixelBuffer};

use super::{seed, send_to_app, ui, App};
use crate::download::{self, Downloads, Job, Step};
use crate::ytdlp::{self, Hit, Query, Site};
use crate::{clock, covers, online, tools, volume, window};

/// Small pictures held in RAM, about 20 KB each.
const KEEP_PICTURES: usize = 250;

type Picture = SharedPixelBuffer<Rgb8Pixel>;

/// Loads the small pictures of search results, which are never written to disk.
struct Pictures {
    requests: Sender<String>,
    loaded: RefCell<HashMap<String, Option<Image>>>,
    requested: RefCell<HashSet<String>>,
}

impl Pictures {
    fn new(done: impl Fn(String, Option<Picture>) + Send + 'static) -> Self {
        let (requests, inbox) = channel::<String>();
        std::thread::spawn(move || {
            let mut client = None;
            while let Ok(first) = inbox.recv() {
                // The newest ones are on screen.
                let mut waiting: Vec<String> = std::iter::once(first).collect();
                waiting.extend(inbox.try_iter());
                while let Some(url) = waiting.pop() {
                    let client = client.get_or_insert_with(online::Client::default);
                    let picture = client.download(&url).ok().and_then(covers::for_row);
                    done(url, picture);
                    waiting.extend(inbox.try_iter());
                }
            }
        });
        Self {
            requests,
            loaded: RefCell::default(),
            requested: RefCell::default(),
        }
    }

    /// The picture, or an empty one until it is here.
    fn get(&self, url: &str) -> Image {
        if let Some(picture) = self.loaded.borrow().get(url) {
            return picture.clone().unwrap_or_default();
        }
        if self.requested.borrow_mut().insert(url.into()) {
            let _ = self.requests.send(url.into());
        }
        Image::default()
    }

    fn arrived(&self, url: &str, picture: Option<Picture>) {
        self.requested.borrow_mut().remove(url);
        let mut loaded = self.loaded.borrow_mut();
        if loaded.len() >= KEEP_PICTURES {
            loaded.clear();
        }
        loaded.insert(url.into(), picture.map(Image::from_rgb8));
    }
}

/// What can be done with an online song right now.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Mark {
    Free,
    /// In the library, with this ID.
    Owned(i64),
    Preview,
    Busy(Step),
    /// One of several uploads to choose from.
    Option,
    /// Nothing to do, its detail says it all.
    Info,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Row {
    pub source: String,
    pub title: String,
    pub artist: String,
    pub detail: String,
    pub picture: Option<String>,
    pub mark: Mark,
}

pub(super) struct RowModel {
    pictures: Rc<Pictures>,
    rows: RefCell<Vec<Row>>,
    /// Adds an empty row that clears the player bar.
    is_page: bool,
    notify: ModelNotify,
}

impl RowModel {
    fn new(pictures: Rc<Pictures>, is_page: bool) -> Self {
        Self {
            pictures,
            rows: RefCell::default(),
            is_page,
            notify: ModelNotify::default(),
        }
    }

    fn clear(&self) {
        self.rows.borrow_mut().clear();
        self.notify.reset();
    }

    fn push(&self, row: Row) {
        let at = self.rows.borrow().len();
        self.rows.borrow_mut().push(row);
        // The empty last row appears along with the first real one.
        let count = if at == 0 {
            1 + self.is_page as usize
        } else {
            1
        };
        self.notify.row_added(at, count);
    }

    /// Shows different rows, redrawing only what changed.
    pub fn set(&self, rows: Vec<Row>) {
        let old = self.rows.replace(rows);
        let changed: Vec<usize> = {
            let new = self.rows.borrow();
            if new.len() != old.len() {
                drop(new);
                self.notify.reset();
                return;
            }
            (0..old.len()).filter(|&row| old[row] != new[row]).collect()
        };
        for row in changed {
            self.notify.row_changed(row);
        }
    }

    fn picture_arrived(&self, url: &str) {
        let rows = self.rows.borrow();
        let shows = |row: &Row| row.picture.as_deref() == Some(url);
        let matching: Vec<usize> = (0..rows.len()).filter(|&row| shows(&rows[row])).collect();
        drop(rows);
        for row in matching {
            self.notify.row_changed(row);
        }
    }
}

impl Model for RowModel {
    type Data = ui::OnlineSong;

    fn row_count(&self) -> usize {
        match self.rows.borrow().len() {
            0 => 0,
            rows => rows + self.is_page as usize,
        }
    }

    fn row_data(&self, at: usize) -> Option<ui::OnlineSong> {
        let rows = self.rows.borrow();
        let Some(row) = rows.get(at) else {
            let is_end = self.is_page && at == rows.len();
            return is_end.then(|| ui::OnlineSong {
                row: -1,
                ..Default::default()
            });
        };
        let picture = row.picture.as_deref().map(|url| self.pictures.get(url));
        let (mark, progress, track) = match &row.mark {
            Mark::Free => (ui::Mark::Free, 0.0, -1),
            Mark::Preview => (ui::Mark::Preview, 0.0, -1),
            Mark::Option => (ui::Mark::Option, 0.0, -1),
            Mark::Info => (ui::Mark::Info, 0.0, -1),
            Mark::Owned(track) | Mark::Busy(Step::Done(track)) => {
                (ui::Mark::Owned, 1.0, *track as i32)
            }
            Mark::Busy(Step::Waiting) => (ui::Mark::Waiting, 0.0, -1),
            Mark::Busy(Step::Running(part)) => (ui::Mark::Running, *part, -1),
            Mark::Busy(Step::Saving) => (ui::Mark::Running, 1.0, -1),
            Mark::Busy(Step::Failed(_)) => (ui::Mark::Failed, 0.0, -1),
        };
        Some(ui::OnlineSong {
            row: at as i32,
            title: row.title.as_str().into(),
            artist: row.artist.as_str().into(),
            detail: row.detail.as_str().into(),
            cover: picture.unwrap_or_default(),
            seed: seed(&row.source),
            mark,
            progress,
            track,
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A download in the panel.
struct Entry {
    job: Job,
    step: Step,
}

pub struct Online {
    pictures: Rc<Pictures>,
    hits: Vec<Hit>,
    results: Rc<RowModel>,
    /// What was asked for, to recognise it when the page is opened again.
    pub asked: String,
    /// Tells answers to this search from late ones to the last.
    search: u64,
    stop: Arc<AtomicBool>,
    /// While a whole list is being downloaded: its playlist, and the position of its first song.
    taking: Option<(i64, i64)>,

    downloads: Downloads,
    entries: Vec<Entry>,
    panel: Rc<RowModel>,
    import: Rc<RowModel>,
    /// Songs done and failed since the last time nothing was going on.
    finished: (usize, usize),
}

impl Online {
    pub fn new(data: &std::path::Path) -> Self {
        let pictures = Rc::new(Pictures::new(|url, picture| {
            send_to_app(move |app| app.online.picture_arrived(&url, picture));
        }));
        Self {
            results: Rc::new(RowModel::new(pictures.clone(), true)),
            panel: Rc::new(RowModel::new(pictures.clone(), false)),
            import: Rc::new(RowModel::new(pictures.clone(), true)),
            pictures,
            hits: Vec::new(),
            asked: String::new(),
            search: 0,
            stop: Arc::default(),
            taking: None,
            downloads: Downloads::new(data, |id, step| {
                send_to_app(move |app| app.download_moved_on(id, step));
            }),
            entries: Vec::new(),
            finished: (0, 0),
        }
    }

    fn picture_arrived(&self, url: &str, picture: Option<Picture>) {
        self.pictures.arrived(url, picture);
        self.results.picture_arrived(url);
        self.panel.picture_arrived(url);
        self.import.picture_arrived(url);
    }

    pub(super) fn import_rows(&self) -> Rc<RowModel> {
        self.import.clone()
    }

    pub(super) fn step_of(&self, source: &str) -> Option<Step> {
        self.entry(source).map(|entry| entry.step.clone())
    }

    pub(super) fn is_downloading(&self, source: &str) -> bool {
        self.step_of(source).is_some_and(|step| !step.is_over())
    }

    fn entry(&self, source: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.job.source == source)
    }

    fn active(&self) -> usize {
        let active = self.entries.iter().filter(|entry| !entry.step.is_over());
        active.count()
    }

    /// Everything that isn't done yet, for the next time the app starts.
    pub fn unfinished(&self) -> Vec<Job> {
        let left = self.entries.iter().filter_map(|entry| {
            let failed = match &entry.step {
                Step::Done(_) => return None,
                Step::Failed(why) => Some(why.clone()),
                _ => None,
            };
            Some(Job {
                failed,
                ..entry.job.clone()
            })
        });
        left.collect()
    }

    pub fn shut_down(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.downloads.stop();
    }
}

impl App {
    pub(super) fn start_online(&mut self) {
        let state = self.state();
        state.set_online_songs(self.online.results.clone().into());
        state.set_downloads(self.online.panel.clone().into());
        let left = std::fs::read_to_string(self.data.join("downloads.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Vec<Job>>(&text).ok());
        for job in left.unwrap_or_default() {
            match job.failed.clone() {
                Some(why) => {
                    let step = Step::Failed(why);
                    self.online.entries.push(Entry { job, step });
                }
                None => self.start_download(job),
            }
        }
        self.show_downloads();

        if self.settings.find_covers {
            std::thread::spawn(|| {
                let had_it = tools::ytdlp().is_some();
                tools::keep_fresh();
                // More places to look now.
                if !had_it && tools::ytdlp().is_some() {
                    send_to_app(|app| app.find_missing_covers());
                }
            });
        }
    }

    // ---- Searching ----

    /// What pressing Enter would do with the current text.
    pub(super) fn show_search_hint(&self) {
        let (button, hint) = match Query::read(&self.state().get_query()) {
            Query::Words(_) => (
                "Search online",
                "Nothing in your music. Press Enter to search SoundCloud and YouTube.",
            ),
            Query::Link(..) => ("Open link", "Press Enter to open this link."),
            Query::Spotify => (
                "",
                "Spotify links don't work yet, only SoundCloud and YouTube ones.",
            ),
            Query::Unknown => ("", "Only SoundCloud and YouTube links work here."),
        };
        self.state().set_search_button(button.into());
        self.state().set_search_hint(hint.into());
    }

    pub(super) fn search_online(&mut self) {
        let text = self.state().get_query().trim().to_string();
        let query = Query::read(&text);
        match &query {
            Query::Words(words) if words.is_empty() => return,
            Query::Spotify => {
                self.toast("Spotify links don't work yet, only SoundCloud and YouTube ones");
                return;
            }
            Query::Unknown => {
                self.toast("Only SoundCloud and YouTube links work here");
                return;
            }
            Query::Words(_) | Query::Link(..) => {}
        }
        if self.section() != "search" {
            self.open("search");
        }
        self.close_online();
        self.online.asked = text;
        let stop = Arc::new(AtomicBool::new(false));
        self.online.stop = stop.clone();

        let state = self.state();
        state.set_online(true);
        state.set_online_busy(true);
        state.set_online_title(match &query {
            Query::Link(site, _) => format!("Opening {} link", site.name()).into(),
            _ => "Online".into(),
        });
        state.set_online_note(if tools::ytdlp().is_some() {
            "Searching SoundCloud and YouTube...".into()
        } else {
            "Getting yt-dlp first. This only happens once...".into()
        });
        if let Query::Link(..) = &query {
            if tools::ytdlp().is_some() {
                state.set_online_note("Opening the link...".into());
            }
        }

        let search = self.online.search;
        std::thread::spawn(move || {
            let each = |hit| send_to_app(move |app| app.online_hit(search, hit));
            let result = match query {
                Query::Words(words) => ytdlp::search_each(&words, &stop, each),
                Query::Link(site, link) => ytdlp::list(site, &link, &stop, each),
                Query::Spotify | Query::Unknown => Ok(()),
            };
            send_to_app(move |app| app.online_over(search, result));
        });
    }

    /// Back to searching the library alone.
    pub(super) fn close_online(&mut self) {
        self.online.stop.store(true, Ordering::Relaxed);
        self.online.search += 1;
        self.online.asked.clear();
        self.online.hits.clear();
        self.online.results.clear();
        self.online.taking = None;
        let state = self.state();
        state.set_online(false);
        state.set_online_is_list(false);
        state.set_online_taken(false);
        state.set_online_busy(false);
        state.set_online_note("".into());
    }

    fn online_hit(&mut self, search: u64, hit: Hit) {
        if search != self.online.search || hit.link().is_none() {
            return;
        }
        // Searches come as a playlist too, named after the search.
        let from_link = matches!(Query::read(&self.online.asked), Query::Link(..));
        if self.online.hits.is_empty() && from_link {
            let list = hit.playlist_title.as_deref();
            self.state().set_online_is_list(list.is_some());
            self.state()
                .set_online_title(list.unwrap_or("From your link").into());
        }
        let row = self.row_of(&hit);
        self.online.hits.push(hit);
        self.online.results.push(row);
        if self.online.taking.is_some() {
            self.take_from_list(self.online.hits.len() - 1);
            self.show_downloads();
        }
        self.show_online_note();
    }

    fn online_over(&mut self, search: u64, result: Result<()>) {
        if search != self.online.search {
            return;
        }
        self.state().set_online_busy(false);
        self.show_online_note();
        if let Err(error) = result {
            self.state()
                .set_online_note(sentence(&format!("{error:#}")));
        } else if self.online.hits.is_empty() {
            self.state().set_online_note("Nothing found online.".into());
        }
    }

    fn show_online_note(&self) {
        let busy = self.state().get_online_busy();
        let songs = crate::count(self.online.hits.len());
        self.state()
            .set_online_note(if self.online.hits.is_empty() {
                self.state().get_online_note()
            } else if !self.state().get_online_is_list() {
                "".into()
            } else if busy {
                format!("{songs} so far...").into()
            } else {
                let site = self.online.hits[0].site().map_or("", Site::name);
                format!("{site} playlist, {songs}").into()
            });
    }

    fn row_of(&self, hit: &Hit) -> Row {
        let (title, artist) = hit.names();
        let source = hit.source().unwrap_or_default();
        let mark = match self.online.entry(&source) {
            Some(entry) => Mark::Busy(entry.step.clone()),
            None => match self
                .catalogue
                .find_same(&source, &title, &artist, hit.duration)
            {
                Some(track) => Mark::Owned(track),
                None if hit.only_preview() => Mark::Preview,
                None => Mark::Free,
            },
        };
        let site = hit.site().map_or("", Site::name);
        let length = hit.duration.map(|length| clock((length * 1000.0) as i64));
        Row {
            source,
            title,
            artist,
            detail: length.map_or(site.into(), |length| format!("{site}  ·  {length}")),
            picture: hit.small_picture().map(Into::into),
            mark,
        }
    }

    /// Updates which results are in the library or on their way.
    pub(super) fn show_online_marks(&self) {
        if self.online.hits.is_empty() {
            return;
        }
        let rows = self.online.hits.iter().map(|hit| self.row_of(hit));
        self.online.results.set(rows.collect());
    }

    /// Opens a result in the browser, to hear whether it is the right one.
    pub(super) fn hear_online(&self, row: usize) {
        if let Some(link) = self.online.hits.get(row).and_then(Hit::link) {
            window::open_page(link);
        }
    }

    // ---- Downloading ----

    /// Whether there is somewhere to put songs. Says so if not.
    pub(super) fn can_download(&self) -> bool {
        match download::music_folder(&self.library) {
            Ok(_) => true,
            Err(error) => {
                self.toast(&format!("Could not download: {error:#}"));
                false
            }
        }
    }

    pub(super) fn download_one(&mut self, row: usize) {
        if !self.can_download() {
            return;
        }
        if let Some(job) = self
            .online
            .hits
            .get(row)
            .and_then(|hit| download::job(hit, None))
        {
            self.start_download(job);
            self.show_downloads();
            self.show_online_marks();
            self.save_soon();
        }
    }

    /// Downloads a whole list, including what hasn't been listed yet, into a playlist of the same
    /// name. Doing it again only adds what is new.
    pub(super) fn download_list(&mut self) {
        if self.online.taking.is_some() || !self.can_download() {
            return;
        }
        let name = self.state().get_online_title();
        let mut playlists = self.catalogue.playlists().iter();
        let existing = playlists.find(|playlist| playlist.name == name.as_str());
        let playlist = match existing {
            Some(playlist) => Ok(playlist.id),
            None => self.library.create_playlist(&name),
        };
        let taking = playlist.and_then(|id| Ok((id, self.library.playlist_end(id)?)));
        match taking {
            Ok(taking) => self.online.taking = Some(taking),
            Err(error) => {
                self.toast(&format!("Could not make the playlist: {error:#}"));
                return;
            }
        }
        for row in 0..self.online.hits.len() {
            self.take_from_list(row);
        }
        self.toast(&format!("Downloading into the playlist {name}"));
        self.playlists_changed(Ok(()));
        self.show_downloads();
        self.show_online_marks();
        self.state().set_online_taken(true);
        self.save_soon();
    }

    fn take_from_list(&mut self, row: usize) {
        let Some((playlist, first)) = self.online.taking else {
            return;
        };
        let hit = &self.online.hits[row];
        let place = (playlist, first + row as i64);
        match self.row_of(hit).mark {
            Mark::Owned(track) | Mark::Busy(Step::Done(track)) => {
                let _ = self.library.place_in_playlist(playlist, track, place.1);
            }
            Mark::Preview | Mark::Option | Mark::Info => {}
            Mark::Free => {
                if let Some(job) = download::job(hit, Some(place)) {
                    self.start_download(job);
                }
            }
            Mark::Busy(_) => {
                let source = hit.source();
                let mut entries = self.online.entries.iter_mut();
                if let Some(entry) = entries.find(|e| Some(&e.job.source) == source.as_ref()) {
                    entry.job.playlist = Some(place);
                }
            }
        }
    }

    /// Queues a job, or a failed one again.
    pub(super) fn start_download(&mut self, mut job: Job) {
        self.online
            .entries
            .retain(|entry| entry.job.source != job.source);
        job.failed = None;
        job.id = self.online.downloads.add(job.clone());
        // Above everything that is over.
        let entries = &mut self.online.entries;
        let at = entries.iter().position(|entry| entry.step.is_over());
        let at = at.unwrap_or(entries.len());
        let step = Step::Waiting;
        entries.insert(at, Entry { job, step });
    }

    fn download_moved_on(&mut self, id: u64, step: Step) {
        let Some(at) = self
            .online
            .entries
            .iter()
            .position(|entry| entry.job.id == id)
        else {
            return;
        };
        let over = step.is_over();
        let mut entry = self.online.entries.remove(at);
        entry.step = step;
        if let Step::Done(track) = entry.step {
            self.online.finished.0 += 1;
            if let Some((playlist, position)) = entry.job.playlist {
                let _ = self.library.place_in_playlist(playlist, track, position);
            }
        } else if over {
            self.online.finished.1 += 1;
        }
        let (title, step) = (entry.job.title.clone(), entry.step.clone());
        let source = entry.job.source.clone();
        if over {
            // Under what is still going, newest first, with the failed ones on top.
            let failed = matches!(step, Step::Failed(_));
            let below = |other: &Entry| match other.step {
                Step::Done(_) => true,
                Step::Failed(_) => failed,
                _ => false,
            };
            let entries = &mut self.online.entries;
            let to = entries.iter().position(below);
            entries.insert(to.unwrap_or(entries.len()), entry);
        } else {
            self.online.entries.insert(at, entry);
        }

        if let Step::Done(_) = step {
            self.reload_library();
        }
        let imported = if over {
            let ours = self.import_download_over(&source, &step);
            if ours && !matches!(step, Step::Done(_)) {
                // The import page deals with it.
                self.online.entries.retain(|entry| entry.job.id != id);
                self.online.finished.1 = self.online.finished.1.saturating_sub(1);
            }
            ours
        } else {
            // Progress comes many times a second, and the list may be long.
            if self.section() == "import" {
                self.show_import();
            }
            false
        };
        self.show_downloads();
        self.show_online_marks();
        if over {
            self.save_soon();
        }
        if imported {
            // It has its own summary.
            self.online.finished = (0, 0);
        } else if over && self.online.active() == 0 {
            let message = match (std::mem::take(&mut self.online.finished), step) {
                ((1, 0), _) => format!("Downloaded {title}"),
                ((0, 1), Step::Failed(why)) => format!("Could not download {title}: {why}"),
                ((done, 0), _) => format!("{} downloaded", crate::count(done)),
                ((done, failed), _) => {
                    format!("{} downloaded, {failed} failed", crate::count(done))
                }
            };
            self.toast(&message);
        }
    }

    pub(super) fn cancel_download(&mut self, row: usize) {
        if row < self.online.entries.len() {
            let entry = self.online.entries.remove(row);
            self.online.downloads.cancel(entry.job.id);
            self.downloads_changed();
        }
    }

    pub(super) fn cancel_source(&mut self, source: &str) {
        let mut entries = self.online.entries.iter();
        if let Some(row) = entries.position(|entry| entry.job.source == source) {
            self.cancel_download(row);
        }
    }

    pub(super) fn cancel_downloads(&mut self) {
        let (over, active): (Vec<_>, Vec<_>) = std::mem::take(&mut self.online.entries)
            .into_iter()
            .partition(|entry| entry.step.is_over());
        // The waiting ones first, so none of them starts in between.
        for entry in active.iter().rev() {
            self.online.downloads.cancel(entry.job.id);
        }
        self.online.entries = over;
        self.downloads_changed();
    }

    pub(super) fn retry_download(&mut self, row: usize) {
        if let Some(entry) = self.online.entries.get(row) {
            self.start_download(entry.job.clone());
            self.downloads_changed();
        }
    }

    /// The same from a search result.
    pub(super) fn retry_result(&mut self, row: usize) {
        let source = self.online.hits.get(row).and_then(Hit::source);
        let entries = &self.online.entries;
        let at = entries
            .iter()
            .position(|e| Some(&e.job.source) == source.as_ref());
        if let Some(at) = at {
            self.retry_download(at);
        }
    }

    pub(super) fn retry_failed(&mut self) {
        let failed = self.online.entries.iter();
        let failed = failed.filter(|entry| matches!(entry.step, Step::Failed(_)));
        for job in failed.map(|entry| entry.job.clone()).collect::<Vec<_>>() {
            self.start_download(job);
        }
        self.downloads_changed();
    }

    pub(super) fn clear_finished(&mut self) {
        self.online.entries.retain(|entry| !entry.step.is_over());
        self.downloads_changed();
    }

    fn downloads_changed(&mut self) {
        if self.online.active() == 0 {
            self.online.finished = (0, 0);
        }
        self.import_lost_downloads();
        self.show_downloads();
        self.show_online_marks();
        self.save_soon();
    }

    pub(super) fn show_downloads(&self) {
        let rows = self.online.entries.iter().map(|entry| {
            let detail = match &entry.step {
                Step::Waiting => "Waiting".into(),
                Step::Running(part) if *part <= 0.0 => "Starting".into(),
                Step::Running(part) => format!("{:.0}%", part * 100.0).into(),
                Step::Saving => "Saving".into(),
                Step::Done(_) => "In your library".into(),
                Step::Failed(why) => sentence(why),
            };
            Row {
                source: entry.job.source.clone(),
                title: entry.job.title.clone(),
                artist: entry.job.artist.clone(),
                detail: detail.to_string(),
                picture: entry.job.picture.clone(),
                mark: Mark::Busy(entry.step.clone()),
            }
        });
        self.online.panel.set(rows.collect());
        let failed = self.online.unfinished().len() - self.online.active();
        let state = self.state();
        state.set_downloads_active(self.online.active() as i32);
        state.set_downloads_failed(failed as i32);
        let folder = download::music_folder(&self.library);
        state.set_downloads_folder(match folder {
            Ok(folder) => format!("Saved to {}", volume::display(&folder)).into(),
            Err(error) => sentence(&format!("{error:#}")),
        });
    }
}

/// Error messages start small, so they fit after a colon.
pub(super) fn sentence(text: &str) -> slint::SharedString {
    let mut letters = text.chars();
    let first = letters.next().map(|c| c.to_uppercase().to_string());
    format!("{}{}", first.unwrap_or_default(), letters.as_str()).into()
}
