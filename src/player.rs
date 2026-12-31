//! The playback engine. It runs on its own thread and is driven by commands, so any front
//! end can use it.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Cursor;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use symphonia::core::io::MediaSource;

use crate::db::Track;
use crate::decoder::Decoder;
use crate::output::Output;
use crate::queue::Queue;
use crate::volume;

/// Files up to this size are held in RAM (still compressed), so the disk can sleep.
/// Bigger ones, such as hour-long mixes, are read as they play.
const MAX_IN_RAM: u64 = 64 * 1024 * 1024;

/// How often the engine tops up the buffer while playing.
const TICK: Duration = Duration::from_millis(100);

/// Pressing previous later than this into a track restarts it.
const RESTART_AFTER: Duration = Duration::from_secs(3);

const DEVICE_RETRY: Duration = Duration::from_secs(1);

pub enum Command {
    TogglePause,
    Next,
    Previous,
    /// Moves by this many seconds.
    SeekBy(i64),
    /// From 0 to 100.
    SetVolume(u8),
    ToggleShuffle,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Loading,
    Playing,
    Paused,
    Finished,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub state: State,
    /// Index into the list of tracks given to `Player::start`.
    pub track: usize,
    pub position: Duration,
    pub shuffled: bool,
    pub volume: u8,
    /// Problems since the last time the status was read.
    pub messages: Vec<String>,
}

pub struct Player {
    events: Sender<Event>,
    status: Arc<Mutex<Status>>,
}

impl Player {
    /// Starts playing `tracks`, which must not be empty.
    pub fn start(tracks: Arc<Vec<Track>>, shuffled: bool, volume: u8) -> Self {
        let queue = Queue::new(tracks.len(), shuffled);
        let first = queue.current();
        let status = Arc::new(Mutex::new(Status {
            state: State::Loading,
            track: first,
            position: Duration::ZERO,
            shuffled,
            volume,
            messages: Vec::new(),
        }));
        let (events, inbox) = channel();
        let mut engine = Engine {
            tracks,
            queue,
            events: events.clone(),
            status: status.clone(),
            output: None,
            output_id: 0,
            retry_output_at: None,
            deck: None,
            waiting: None,
            ready: None,
            loading: None,
            failed_preload: None,
            failures: 0,
            marks: VecDeque::new(),
            origin: (first, Duration::ZERO),
            paused: false,
            finished: false,
            volume,
        };
        std::thread::spawn(move || {
            engine.go_to(first, Duration::ZERO);
            engine.run(inbox);
        });
        Self { events, status }
    }

    pub fn send(&self, command: Command) {
        let _ = self.events.send(Event::Command(command));
    }

    pub fn status(&self) -> Status {
        let mut status = self.status.lock().unwrap();
        let messages = std::mem::take(&mut status.messages);
        Status {
            messages,
            ..status.clone()
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.events.send(Event::Quit);
    }
}

enum Event {
    Command(Command),
    Loaded(usize, Result<Box<dyn MediaSource>, LoadError>),
    /// The output with this ID stopped working.
    OutputLost(u64),
    Quit,
}

enum LoadError {
    DriveOffline,
    Failed(String),
}

/// The track being decoded. The speakers run up to a second behind it.
struct Deck {
    track: usize,
    decoder: Decoder,
    /// Decoded samples, from `sent` on not yet handed to the output.
    block: Vec<f32>,
    sent: usize,
    /// Position the next block starts at, set until it has been marked on the output.
    unmarked: Option<Duration>,
}

/// From this output frame on, `track` is heard, starting at `position`.
struct Mark {
    frame: u64,
    track: usize,
    position: Duration,
}

struct Engine {
    tracks: Arc<Vec<Track>>,
    queue: Queue,
    events: Sender<Event>,
    status: Arc<Mutex<Status>>,

    output: Option<Output>,
    output_id: u64,
    retry_output_at: Option<Instant>,

    deck: Option<Deck>,
    /// The track to play as soon as its file is loaded, and where to start.
    waiting: Option<(usize, Duration)>,
    ready: Option<(usize, Box<dyn MediaSource>)>,
    loading: Option<usize>,
    failed_preload: Option<usize>,
    /// Tracks in a row that could not be played.
    failures: usize,

    marks: VecDeque<Mark>,
    /// What counts as heard until the output reaches a mark.
    origin: (usize, Duration),
    paused: bool,
    finished: bool,
    volume: u8,
}

impl Engine {
    fn run(&mut self, inbox: Receiver<Event>) {
        loop {
            self.pump();
            self.preload();
            self.publish();

            // Paused or done, there is nothing to do until something happens.
            let event = if self.paused || self.status.lock().unwrap().state == State::Finished {
                inbox.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                inbox.recv_timeout(TICK)
            };
            match event {
                Ok(Event::Command(command)) => self.command(command),
                Ok(Event::Loaded(track, result)) => self.loaded(track, result),
                Ok(Event::OutputLost(id)) if id == self.output_id => self.reopen_output(),
                Ok(Event::OutputLost(_)) | Err(RecvTimeoutError::Timeout) => {}
                Ok(Event::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        if let Some(output) = self.output.as_ref().filter(|_| !self.paused) {
            let _ = output.pause();
        }
    }

    fn command(&mut self, command: Command) {
        let (track, position) = self.heard();
        match command {
            Command::TogglePause => {
                self.paused = !self.paused;
                let result = match &self.output {
                    Some(output) if self.paused => output.pause(),
                    Some(output) => output.resume(),
                    None => Ok(()),
                };
                if result.is_err() {
                    self.reopen_output();
                }
            }
            Command::Next => {
                self.queue.set_current(track);
                match self.queue.next() {
                    Some(next) => self.go_to(next, Duration::ZERO),
                    None => self.finish(),
                }
            }
            Command::Previous => {
                self.queue.set_current(track);
                let target = match self.queue.previous() {
                    Some(previous) if position < RESTART_AFTER => previous,
                    _ => track,
                };
                self.go_to(target, Duration::ZERO);
            }
            Command::SeekBy(seconds) => {
                let step = Duration::from_secs(seconds.unsigned_abs());
                let target = if seconds < 0 {
                    position.saturating_sub(step)
                } else {
                    position + step
                };
                let length = self.tracks[track].duration_ms;
                if length.is_some_and(|ms| target.as_millis() as i64 >= ms) {
                    self.command(Command::Next);
                } else {
                    self.go_to(track, target);
                }
            }
            Command::SetVolume(volume) => {
                self.volume = volume.min(100);
                if let Some(output) = &self.output {
                    output.set_volume(gain(self.volume));
                }
            }
            Command::ToggleShuffle => {
                self.queue.set_current(track);
                self.queue.set_shuffled(!self.queue.is_shuffled());
                // The next track may already be decoding, but it is no longer next.
                if self.deck.as_ref().is_none_or(|deck| deck.track != track) {
                    self.go_to(track, position);
                }
            }
        }
    }

    /// Drops what is queued and plays `track` from `position`.
    fn go_to(&mut self, track: usize, position: Duration) {
        if self.output.as_ref().is_some_and(|output| !output.flush()) {
            self.output = None;
        }
        self.marks.clear();
        self.origin = (track, position);
        self.queue.set_current(track);
        self.finished = false;
        self.waiting = None;

        if let Some(deck) = self.deck.as_mut().filter(|deck| deck.track == track) {
            deck.block.clear();
            deck.sent = 0;
            deck.unmarked = Some(position);
            if deck.decoder.seek(position).is_ok() {
                return;
            }
        }
        self.deck = None;
        self.waiting = Some((track, position));
        self.load(track);
    }

    fn finish(&mut self) {
        if self.output.as_ref().is_some_and(|output| !output.flush()) {
            self.output = None;
        }
        self.deck = None;
        self.waiting = None;
        self.finished = true;
    }

    /// Moves audio along until the output is full or something has to be waited for.
    fn pump(&mut self) {
        while !self.paused {
            if self.deck.is_none() && !self.start_deck() {
                return;
            }
            if !self.prepare_output() {
                return;
            }
            let (Some(deck), Some(output)) = (&mut self.deck, &mut self.output) else {
                return;
            };

            if deck.sent < deck.block.len() {
                if let Some(position) = deck.unmarked.take() {
                    self.marks.push_back(Mark {
                        frame: output.written(),
                        track: deck.track,
                        position,
                    });
                }
                deck.sent += output.write(&deck.block[deck.sent..]);
                if deck.sent < deck.block.len() {
                    return;
                }
            }

            deck.sent = 0;
            match deck.decoder.read(&mut deck.block) {
                Ok(true) => self.failures = 0,
                Ok(false) => {
                    self.deck = None;
                    self.play_next();
                }
                Err(error) => {
                    let track = deck.track;
                    self.deck = None;
                    self.skip(track, &format!("{error:#}"));
                }
            }
        }
    }

    /// Opens the waiting track if its file has arrived.
    fn start_deck(&mut self) -> bool {
        let Some((track, position)) = self.waiting else {
            return false;
        };
        let Some((_, source)) = self.ready.take_if(|(ready, _)| *ready == track) else {
            self.load(track);
            return false;
        };
        self.waiting = None;
        let opened = Decoder::open(source).and_then(|mut decoder| {
            if !position.is_zero() {
                decoder.seek(position)?;
            }
            Ok(decoder)
        });
        match opened {
            Ok(decoder) => {
                self.deck = Some(Deck {
                    track,
                    decoder,
                    block: Vec::new(),
                    sent: 0,
                    unmarked: Some(position),
                });
                true
            }
            Err(error) => {
                self.skip(track, &format!("{error:#}"));
                false
            }
        }
    }

    /// Makes sure the output is open at the deck's sample rate.
    fn prepare_output(&mut self) -> bool {
        let Some(rate) = self.deck.as_ref().map(|deck| deck.decoder.rate()) else {
            return false;
        };
        if let Some(output) = &self.output {
            if output.rate() == rate {
                return true;
            }
            // Let the previous track finish before switching rates.
            if output.consumed() < output.written() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
            self.output = None;
            self.marks.clear();
        }
        if self.retry_output_at.is_some_and(|at| Instant::now() < at) {
            return false;
        }

        self.output_id += 1;
        let (id, events) = (self.output_id, self.events.clone());
        let on_lost = move || {
            let _ = events.send(Event::OutputLost(id));
        };
        match Output::open(rate, gain(self.volume), on_lost) {
            Ok(output) => {
                self.output = Some(output);
                self.retry_output_at = None;
                true
            }
            Err(error) => {
                if self.retry_output_at.is_none() {
                    self.message(format!("{error:#}, will keep trying"));
                }
                self.retry_output_at = Some(Instant::now() + DEVICE_RETRY);
                false
            }
        }
    }

    /// Carries on from the same spot on whatever the default device is now.
    fn reopen_output(&mut self) {
        let (track, position) = self.heard();
        self.output = None;
        if !self.finished || self.deck.is_some() {
            self.go_to(track, position);
        }
    }

    fn play_next(&mut self) {
        match self.queue.next() {
            Some(next) => {
                self.queue.set_current(next);
                self.waiting = Some((next, Duration::ZERO));
            }
            None => self.finished = true,
        }
    }

    fn skip(&mut self, track: usize, reason: &str) {
        self.message(format!("Skipped {}: {reason}", self.tracks[track].title));
        self.failures += 1;
        if self.failures >= self.queue.len() {
            self.finished = true;
        } else {
            self.play_next();
        }
    }

    fn load(&mut self, track: usize) {
        let is_ready = self
            .ready
            .as_ref()
            .is_some_and(|(ready, _)| *ready == track);
        if is_ready || self.loading == Some(track) {
            return;
        }
        self.loading = Some(track);
        let (tracks, events) = (self.tracks.clone(), self.events.clone());
        std::thread::spawn(move || {
            let result = read_track(&tracks[track]);
            let _ = events.send(Event::Loaded(track, result));
        });
    }

    fn loaded(&mut self, track: usize, result: Result<Box<dyn MediaSource>, LoadError>) {
        if self.loading == Some(track) {
            self.loading = None;
        }
        let wanted = self.waiting.is_some_and(|(waiting, _)| waiting == track);
        match result {
            Ok(source) if wanted || self.queue.next() == Some(track) => {
                self.ready = Some((track, source));
            }
            Ok(_) => {}
            // Try again once it is really needed.
            Err(_) if !wanted => self.failed_preload = Some(track),
            Err(LoadError::Failed(reason)) => {
                self.waiting = None;
                self.skip(track, &reason);
            }
            Err(LoadError::DriveOffline) => {
                self.message("The music drive is not connected".into());
                self.waiting = None;
                self.finished = true;
            }
        }
    }

    /// Loads the next file early, hiding the time a sleeping hard drive needs to spin up.
    fn preload(&mut self) {
        if self.waiting.is_some() || self.finished {
            return;
        }
        if let Some(next) = self.queue.next() {
            if self.failed_preload != Some(next) {
                self.load(next);
            }
        }
    }

    /// The track and position coming out of the speakers.
    fn heard(&mut self) -> (usize, Duration) {
        let Some(output) = &self.output else {
            return self.origin;
        };
        let consumed = output.consumed();
        while self.marks.get(1).is_some_and(|mark| mark.frame <= consumed) {
            self.marks.pop_front();
        }
        match self.marks.front().filter(|mark| mark.frame <= consumed) {
            Some(mark) => {
                let played = (consumed - mark.frame) as f64 / output.rate() as f64;
                self.origin = (mark.track, mark.position + Duration::from_secs_f64(played));
                self.origin
            }
            None => self.origin,
        }
    }

    fn message(&self, text: String) {
        self.status.lock().unwrap().messages.push(text);
    }

    fn publish(&mut self) {
        let (track, position) = self.heard();
        let playing = self
            .output
            .as_ref()
            .is_some_and(|output| output.consumed() < output.written());
        let mut status = self.status.lock().unwrap();
        status.state = if self.finished && !playing {
            State::Finished
        } else if self.paused {
            State::Paused
        } else if playing {
            State::Playing
        } else {
            State::Loading
        };
        status.track = track;
        status.position = position;
        status.shuffled = self.queue.is_shuffled();
        status.volume = self.volume;
    }
}

/// Loudness is not linear, so a straight percentage would do little until near the bottom.
fn gain(volume: u8) -> f32 {
    (volume as f32 / 100.0).powi(3)
}

fn read_track(track: &Track) -> Result<Box<dyn MediaSource>, LoadError> {
    let mount = volume::online()
        .remove(&track.volume)
        .ok_or(LoadError::DriveOffline)?;
    read_file(&mount.join(&track.rel_path)).map_err(|error| {
        // One bad file, or was the whole drive pulled just now?
        if mount.read_dir().is_ok() {
            LoadError::Failed(error.to_string())
        } else {
            LoadError::DriveOffline
        }
    })
}

fn read_file(path: &Path) -> std::io::Result<Box<dyn MediaSource>> {
    let file = File::open(path)?;
    if file.metadata()?.len() > MAX_IN_RAM {
        return Ok(Box::new(file));
    }
    drop(file);
    Ok(Box::new(Cursor::new(std::fs::read(path)?)))
}
