//! The lyrics next to the cover: getting them, and following the song.

use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use slint::{ComponentHandle, ModelRc, VecModel};

use super::{run_while, send_to_app, ui, App};
use crate::db::Track;
use crate::genius::{self, Copied, Found};
use crate::lyrics::{self, From, Kind, Line, Lyrics, Synced};
use crate::online::lead;
use crate::player::Command;
use crate::{sync, tools, volume, window};

/// A line lights up just before it is sung, which looks more in time than being exact.
const LEAD: u32 = 180;
/// Songs that are skipped sooner aren't worth asking the internet about.
const SETTLE: Duration = Duration::from_millis(350);

/// How long a copied Genius page is waited for, and how often the clipboard is checked.
const PATIENCE: Duration = Duration::from_secs(5 * 60);
const CHECK_COPY: u64 = 400;

/// Counts up with every song looked up, so late answers can be told apart.
static ASKED: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub struct LyricsView {
    /// The song they are of.
    song: Option<i64>,
    lines: Vec<Line>,
    timed: bool,
    /// The same as they came, if Rustify worked out the times itself.
    source: Option<(Vec<Line>, bool)>,
}

/// A song whose lyrics the user went to copy. The music may move on in the meantime.
pub struct Wanted {
    track: Track,
    until: Instant,
    /// The state of the clipboard that was looked at last.
    seen: u32,
    /// The name of a page that looked like another song. Copying it again settles it.
    doubt: Option<String>,
}

impl App {
    /// Gets the current song's lyrics, unless they are up already or nobody is looking.
    pub(super) fn want_lyrics(&mut self) {
        let song = self.current.as_ref().map(|track| track.id);
        if self.state().get_stage() == ui::StageMode::Lyrics && song != self.lyrics.song {
            self.load_lyrics(false);
        }
    }

    fn load_lyrics(&mut self, again: bool) {
        let Some(track) = self.current.clone() else {
            return;
        };
        self.clear_lyrics();
        self.lyrics.song = Some(track.id);
        self.show_wanted("");
        self.state().set_lyrics_state(ui::LyricsState::Looking);
        let asked = ASKED.fetch_add(1, Ordering::Relaxed) + 1;
        let (folder, online) = (self.data.join("lyrics"), self.settings.find_lyrics);
        std::thread::spawn(move || {
            let here = |found: Option<Lyrics>| {
                let synced = match &found {
                    Some(Lyrics::Timed(lines, _)) => lyrics::synced(&folder, &track, lines, true),
                    Some(Lyrics::Plain(lines, _)) => lyrics::synced(&folder, &track, lines, false),
                    _ => Synced::NotTried,
                };
                send_to_app(move |app| {
                    if ASKED.load(Ordering::Relaxed) == asked {
                        app.show_lyrics(found, synced);
                    }
                })
            };
            if let Some(found) = lyrics::at_hand(&folder, &track) {
                return here(Some(found));
            }
            if !online && !again {
                return here(Some(Lyrics::None));
            }
            std::thread::sleep(SETTLE);
            if ASKED.load(Ordering::Relaxed) == asked {
                // Says that it is looking, as this can take a few seconds.
                here(None);
                here(Some(lyrics::look_up(&folder, &track, again)));
            }
        });
    }

    fn show_lyrics(&mut self, found: Option<Lyrics>, synced: Synced) {
        let Some(found) = found else {
            self.state().set_lyrics_shown(true);
            return;
        };
        let (mut state, mut lines, from) = match found {
            Lyrics::Timed(lines, from) => (ui::LyricsState::Timed, lines, Some(from)),
            Lyrics::Plain(lines, from) => (ui::LyricsState::Plain, lines, Some(from)),
            Lyrics::Instrumental => (ui::LyricsState::Instrumental, Vec::new(), None),
            Lyrics::None => (ui::LyricsState::None, Vec::new(), None),
            Lyrics::Unreachable => (ui::LyricsState::Unreachable, Vec::new(), None),
        };
        let unsure = synced == Synced::Unsure;
        let mut source = None;
        if let Synced::Done(times) = synced {
            source = Some((lines, state == ui::LyricsState::Timed));
            (state, lines) = (ui::LyricsState::Timed, times);
        }
        let rows: Vec<ui::LyricLine> = lines
            .iter()
            .map(|line| ui::LyricLine {
                text: line.text.as_str().into(),
                words: pieces(&line.text),
                times: ModelRc::from(Rc::new(VecModel::from_iter(
                    line.words
                        .iter()
                        .map(|at| at.saturating_sub(line.start) as i32),
                ))),
                kind: match line.kind {
                    Kind::Line => ui::LineKind::Words,
                    Kind::Backing => ui::LineKind::Backing,
                    Kind::Heading => ui::LineKind::Heading,
                    Kind::Break => ui::LineKind::Pause,
                },
            })
            .collect();
        self.lyrics.timed = state == ui::LyricsState::Timed;
        self.lyrics.lines = lines;
        self.lyrics.source = source;
        let app = self.state();
        // First, so the line being sung is where it belongs from the start.
        app.set_lyrics_line(-1);
        self.follow_lyrics();
        let app = self.state();
        app.set_lyrics(ModelRc::from(Rc::new(VecModel::from(rows))));
        let from = match from {
            Some(From::User) => "Added by you",
            Some(From::File) => "From the file",
            _ => "From LRCLIB",
        };
        let synced = self.lyrics.source.is_some();
        let by_us = if synced { ", synced by Rustify" } else { "" };
        app.set_lyrics_from(format!("{from}{by_us}").into());
        app.set_lyrics_state(state);
        app.set_lyrics_shown(true);
        self.show_sync(unsure);
        // Once the user said yes to the download, the rest goes by itself.
        let plain = state == ui::LyricsState::Plain;
        if plain && !unsure && self.settings.sync_lyrics && tools::listener().is_some() {
            self.sync_lyrics(false);
        }
    }

    /// Shows how the current song's lyrics get, or got, their times.
    fn show_sync(&self, unsure: bool) {
        let app = self.state();
        app.set_lyrics_sync(match &self.syncing {
            Some(song) if Some(*song) == self.lyrics.song => ui::LyricsSync::Working,
            _ if self.lyrics.source.is_some() => ui::LyricsSync::Done,
            _ if unsure => ui::LyricsSync::Unsure,
            _ => ui::LyricsSync::Offer,
        });
    }

    /// Works out when the current song's lyrics are sung, one song at a time.
    /// `anyway` takes even a result it isn't sure of.
    pub(super) fn sync_lyrics(&mut self, anyway: bool) {
        let track = self.current.clone();
        let Some(track) = track.filter(|track| Some(track.id) == self.lyrics.song) else {
            return;
        };
        if self.syncing.is_some() || self.lyrics.source.is_some() || self.lyrics.lines.is_empty() {
            return;
        }
        self.syncing = Some(track.id);
        self.show_sync(false);
        self.show_sync_part(track.id, tools::listener().is_none(), 0.0);
        let (lines, timed) = (self.lyrics.lines.clone(), self.lyrics.timed);
        let folder = self.data.join("lyrics");
        std::thread::spawn(move || {
            let result = sync_song(&folder, &track, (&lines, timed), anyway);
            send_to_app(move |app| app.synced(track.id, result));
        });
    }

    fn synced(&mut self, song: i64, result: anyhow::Result<bool>) {
        self.syncing = None;
        let here = self.lyrics.song == Some(song);
        match result {
            Ok(true) if here && !self.state().get_lyrics_editing() => self.load_lyrics(false),
            Ok(found) => {
                self.show_sync(here && !found);
                if here && !found {
                    self.toast("Couldn't hear these words well enough to sync them");
                }
                // The music moved on while this was busy.
                let waiting = !here && self.state().get_lyrics_state() == ui::LyricsState::Plain;
                if waiting && !self.state().get_lyrics_editing() {
                    self.load_lyrics(false);
                }
            }
            Err(error) => {
                self.show_sync(false);
                self.toast(&format!("Could not sync the lyrics: {error:#}"));
            }
        }
    }

    fn show_sync_part(&self, song: i64, fetching: bool, part: f32) {
        if self.lyrics.song == Some(song) {
            let app = self.state();
            app.set_lyrics_sync_fetching(fetching);
            app.set_lyrics_sync_part(part);
        }
    }

    /// Goes back to the lyrics as they came. Not tried again unless the user asks.
    pub(super) fn unsync_lyrics(&mut self) {
        let track = self.current.clone();
        let track = track.filter(|track| Some(track.id) == self.lyrics.song);
        if let (Some(track), Some((lines, timed))) = (track, &self.lyrics.source) {
            let source = (lines.as_slice(), *timed);
            match lyrics::keep_synced(&self.data.join("lyrics"), &track, source, None) {
                Ok(()) => self.load_lyrics(false),
                Err(error) => self.toast(&format!("Could not change the lyrics: {error:#}")),
            }
        }
    }

    pub(super) fn clear_lyrics(&mut self) {
        self.lyrics = LyricsView::default();
        ASKED.fetch_add(1, Ordering::Relaxed);
        let app = self.state();
        app.set_lyrics_shown(false);
        app.set_lyrics_waiting(false);
        app.set_lyrics_editing(false);
        app.set_lyrics_state(ui::LyricsState::Empty);
        app.set_lyrics(ModelRc::default());
        app.set_lyrics_line(-1);
    }

    /// Lights up the line being sung.
    pub(super) fn follow_lyrics(&self) {
        let song = self.current.as_ref().map(|track| track.id);
        if !self.lyrics.timed || song != self.lyrics.song {
            return;
        }
        let now = self.player.position().as_millis() as u32;
        let lines = &self.lyrics.lines;
        let line = lyrics::line_at(lines, now + LEAD);
        let app = self.ui.global::<ui::App>();
        let shown = line.map_or(-1, |line| line as i32);
        if app.get_lyrics_line() != shown {
            // How far into the line the song is already, such as after a jump.
            app.set_lyrics_late(line.map_or(0, |line| {
                (now + LEAD).saturating_sub(lines[line].start) as i32
            }));
            app.set_lyrics_sweep(line.map_or(0.0, |line| {
                let next = lines.get(line + 1).map_or(u32::MAX, |next| next.start);
                ((next - lines[line].start) as f32 * 0.45).min(1500.0)
            }));
            app.set_lyrics_line(shown);
        }
        if let Some(line) = line.filter(|&line| lines[line].kind == Kind::Break) {
            let start = lines[line].start;
            let end = lines.get(line + 1).map_or(start, |next| next.start);
            let part = (now + LEAD - start) as f32 / end.saturating_sub(start).max(1) as f32;
            app.set_lyrics_pause(part.clamp(0.0, 1.0));
        }
    }

    pub(super) fn seek_lyric(&mut self, line: usize) {
        if let Some(line) = self.lyrics.lines.get(line) {
            let to = Duration::from_millis(line.start as u64);
            self.player.send(Command::SeekTo(to));
        }
    }

    /// Opens the song on Genius, and keeps its lyrics as soon as the page is copied.
    pub(super) fn find_on_genius(&mut self) {
        if let Some(track) = &self.current {
            self.wanted_lyrics = Some(Wanted {
                track: track.clone(),
                until: Instant::now() + PATIENCE,
                seen: window::clipboard_count(),
                doubt: None,
            });
            let artist = lead(track.artist.as_deref().unwrap_or_default());
            let words = format!("{artist} {}", track.title);
            let query: String = words.trim().bytes().map(escape).collect();
            window::open_page(&format!("https://genius.com/search?q={query}"));
            self.show_wanted("");
        }
    }

    pub(super) fn stop_waiting(&mut self) {
        self.wanted_lyrics = None;
        self.show_wanted("");
    }

    /// Shows whether the current song is waited for, and watches the clipboard only as long as
    /// any is.
    fn show_wanted(&self, problem: &str) {
        let wanted = self.wanted_lyrics.as_ref().map(|wanted| wanted.track.id);
        let app = self.state();
        app.set_lyrics_waiting(wanted.is_some() && wanted == self.lyrics.song);
        app.set_lyrics_problem(problem.into());
        let timer = &self.copy_timer;
        run_while(wanted.is_some(), timer, CHECK_COPY, App::check_copy);
    }

    fn check_copy(&mut self) {
        let Some(wanted) = &mut self.wanted_lyrics else {
            return;
        };
        if Instant::now() > wanted.until {
            return self.stop_waiting();
        }
        let count = window::clipboard_count();
        if count == wanted.seen {
            return;
        }
        // Another program may be busy with it, then the next round looks again.
        let Some(copied) = window::clipboard() else {
            return;
        };
        wanted.seen = count;
        let (words, page) = match genius::read(&copied) {
            Found::Lyrics(words, page) => (words, page),
            Found::NoLyrics => {
                let problem = "There are no lyrics on that page. Open the song itself first.";
                return self.show_wanted(problem);
            }
            Found::Other => return,
        };
        if let Some(page) = page.filter(|page| !genius::may_be(page, &wanted.track.title)) {
            if wanted.doubt.as_ref() != Some(&page) {
                let problem = format!("That page is for “{page}”. If it's right, copy it again.");
                wanted.doubt = Some(page);
                return self.show_wanted(&problem);
            }
        }
        let track = wanted.track.clone();
        self.stop_waiting();
        match lyrics::keep(&self.data.join("lyrics"), &track, &words) {
            Ok(()) if self.lyrics.song == Some(track.id) => {
                self.close_lyrics_editor();
                self.load_lyrics(false);
            }
            Ok(()) => self.toast(&format!("Kept the lyrics of {}", track.title)),
            Err(error) => self.toast(&format!("Could not save the lyrics: {error:#}")),
        }
    }

    pub(super) fn edit_lyrics(&mut self) {
        // The times that were worked out follow by themselves, so only the words need changing.
        let (lines, timed) = match &self.lyrics.source {
            Some((lines, timed)) => (lines, *timed),
            None => (&self.lyrics.lines, self.lyrics.timed),
        };
        let text = lyrics::write(lines, timed);
        let app = self.state();
        app.set_lyrics_draft(text.into());
        app.set_lyrics_editing(true);
    }

    pub(super) fn close_lyrics_editor(&mut self) {
        let app = self.state();
        app.set_lyrics_editing(false);
        app.set_lyrics_draft("".into());
        // Hands the keyboard back to the player.
        app.set_song_clicks(app.get_song_clicks().wrapping_add(1));
    }

    /// Nothing at all means that this song should show none.
    pub(super) fn save_lyrics(&mut self, text: &str) {
        self.close_lyrics_editor();
        let track = self.current.clone();
        // Not if the next song began while the user was still typing.
        let Some(track) = track.filter(|track| Some(track.id) == self.lyrics.song) else {
            return;
        };
        if matches!(&self.wanted_lyrics, Some(wanted) if wanted.track.id == track.id) {
            self.stop_waiting();
        }
        // A whole page may have been pasted by hand.
        let pasted = genius::read(&Copied {
            text: text.into(),
            address: None,
        });
        let text = match &pasted {
            Found::Lyrics(words, Some(_)) => words,
            _ => text,
        };
        match lyrics::keep(&self.data.join("lyrics"), &track, text) {
            Ok(()) => self.load_lyrics(false),
            Err(error) => self.toast(&format!("Could not save the lyrics: {error:#}")),
        }
    }

    pub(super) fn look_up_lyrics(&mut self) {
        if let Some(track) = &self.current {
            lyrics::forget(&self.data.join("lyrics"), track);
            self.load_lyrics(true);
        }
    }
}

/// Returns whether it could tell when the words are sung.
fn sync_song(
    folder: &Path,
    track: &Track,
    (lines, timed): (&[Line], bool),
    anyway: bool,
) -> anyhow::Result<bool> {
    let drive = volume::online().remove(&track.volume);
    let song = drive
        .context("its drive is not there")?
        .join(&track.rel_path);
    let show = |fetching| {
        let (song, mut shown) = (track.id, 0.0);
        move |part: f32| {
            // Not more often than can be seen.
            if part - shown >= 0.01 {
                shown = part;
                send_to_app(move |app| app.show_sync_part(song, fetching, part));
            }
        }
    };
    let listener = tools::get_listener(show(true)).context("the download failed")?;
    send_to_app({
        let song = track.id;
        move |app| app.show_sync_part(song, false, 0.0)
    });
    let times = sync::run(&listener, &song, lines, anyway, show(false))?;
    lyrics::keep_synced(folder, track, (lines, timed), times.as_deref())?;
    Ok(times.is_some())
}

/// The words of a line, if it is written with spaces and from left to right.
fn pieces(text: &str) -> ModelRc<slint::SharedString> {
    let right_to_left = |c| matches!(c, '\u{590}'..='\u{8ff}' | '\u{fb1d}'..='\u{fefc}');
    let words: Vec<slint::SharedString> = text.split_whitespace().map(Into::into).collect();
    // One long piece couldn't wrap, and some languages are written without spaces.
    let fits = words
        .iter()
        .all(|word| word.chars().count() <= 16 && word.len() <= 30);
    if fits && !text.contains(right_to_left) {
        ModelRc::from(Rc::new(VecModel::from(words)))
    } else {
        ModelRc::default()
    }
}

/// One byte of text in a web address.
fn escape(byte: u8) -> String {
    match byte {
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (byte as char).to_string(),
        b' ' => "+".into(),
        _ => format!("%{byte:02X}"),
    }
}
