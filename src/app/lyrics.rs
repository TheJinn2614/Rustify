//! The lyrics next to the cover: getting them, and following the song.

use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, VecModel};

use super::{send_to_app, ui, App};
use crate::lyrics::{self, From, Kind, Line, Lyrics};
use crate::online::lead;
use crate::player::Command;
use crate::window;

/// A line lights up just before it is sung, which looks more in time than being exact.
const LEAD: u32 = 180;
/// Songs that are skipped sooner aren't worth asking the internet about.
const SETTLE: Duration = Duration::from_millis(350);

/// Counts up with every song looked up, so late answers can be told apart.
static ASKED: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub struct LyricsView {
    /// The song they are of.
    song: Option<i64>,
    lines: Vec<Line>,
    timed: bool,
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
        self.state().set_lyrics_state(ui::LyricsState::Looking);
        let asked = ASKED.fetch_add(1, Ordering::Relaxed) + 1;
        let (folder, online) = (self.data.join("lyrics"), self.settings.find_lyrics);
        std::thread::spawn(move || {
            let here = |found| {
                send_to_app(move |app| {
                    if ASKED.load(Ordering::Relaxed) == asked {
                        app.show_lyrics(found);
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

    fn show_lyrics(&mut self, found: Option<Lyrics>) {
        let Some(found) = found else {
            self.state().set_lyrics_shown(true);
            return;
        };
        let (state, lines, from) = match found {
            Lyrics::Timed(lines, from) => (ui::LyricsState::Timed, lines, Some(from)),
            Lyrics::Plain(lines, from) => (ui::LyricsState::Plain, lines, Some(from)),
            Lyrics::Instrumental => (ui::LyricsState::Instrumental, Vec::new(), None),
            Lyrics::None => (ui::LyricsState::None, Vec::new(), None),
            Lyrics::Unreachable => (ui::LyricsState::Unreachable, Vec::new(), None),
        };
        let rows: Vec<ui::LyricLine> = lines
            .iter()
            .map(|line| ui::LyricLine {
                text: line.text.as_str().into(),
                words: pieces(&line.text),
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
        let app = self.state();
        // First, so the line being sung is where it belongs from the start.
        app.set_lyrics_line(-1);
        self.follow_lyrics();
        let app = self.state();
        app.set_lyrics(ModelRc::from(Rc::new(VecModel::from(rows))));
        app.set_lyrics_from(
            match from {
                Some(From::User) => "Added by you",
                Some(From::File) => "From the file",
                _ => "From LRCLIB",
            }
            .into(),
        );
        app.set_lyrics_state(state);
        app.set_lyrics_shown(true);
    }

    pub(super) fn clear_lyrics(&mut self) {
        self.lyrics = LyricsView::default();
        ASKED.fetch_add(1, Ordering::Relaxed);
        let app = self.state();
        app.set_lyrics_shown(false);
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

    pub(super) fn find_on_genius(&self) {
        if let Some(track) = &self.current {
            let artist = lead(track.artist.as_deref().unwrap_or_default());
            let words = format!("{artist} {}", track.title);
            let query: String = words.trim().bytes().map(escape).collect();
            window::open_page(&format!("https://genius.com/search?q={query}"));
        }
    }

    pub(super) fn edit_lyrics(&mut self) {
        let text = lyrics::write(&self.lyrics.lines, self.lyrics.timed);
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
