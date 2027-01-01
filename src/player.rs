//! The playback engine. It runs on its own thread and is driven by commands, so any front
//! end can use it.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Cursor;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use symphonia::core::io::MediaSource;

use crate::db::Track;
use crate::decoder::Decoder;
use crate::output::{Output, Tap};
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
    /// Replaces the queue. Starts at `start`, or anywhere when shuffled without one.
    Play {
        tracks: Vec<Track>,
        start: Option<usize>,
        shuffled: bool,
        paused: bool,
    },
    /// Plays tracks right after the current one, or after others queued by hand.
    Enqueue {
        tracks: Vec<Track>,
        next: bool,
    },
    /// Takes an upcoming track out, by its index in the queue's track list.
    Dequeue(usize),
    /// Moves an upcoming track to just after another, or to the front of its part without one.
    Move {
        track: usize,
        after: Option<usize>,
        /// Whether it lands among those queued by hand.
        queued: bool,
    },
    /// Takes out everything after the current track.
    ClearQueue,
    /// Jumps to a track by its index in the queue's track list.
    JumpTo(usize),
    TogglePause,
    SetPaused(bool),
    Next,
    Previous,
    /// Moves by this many seconds.
    SeekBy(i64),
    SeekTo(Duration),
    /// From 0 to 100.
    SetVolume(u8),
    ToggleShuffle,
    SetRepeat(Repeat),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    /// Nothing has been queued yet.
    Idle,
    Loading,
    Playing,
    Paused,
    Finished,
}

#[derive(Clone)]
pub struct Status {
    pub state: State,
    pub tracks: Arc<Vec<Track>>,
    /// Index into `tracks`.
    pub track: usize,
    pub position: Duration,
    /// Indexes of the tracks that play next.
    pub upcoming: Arc<Vec<usize>>,
    /// How many of those were queued by hand. They come first.
    pub queued: usize,
    pub shuffled: bool,
    pub repeat: Repeat,
    pub volume: u8,
    /// Problems since the last time the status was read.
    pub messages: Vec<String>,
}

impl Status {
    pub fn current(&self) -> Option<&Track> {
        self.tracks.get(self.track)
    }
}

pub struct Player {
    events: Sender<Event>,
    status: Arc<Mutex<Status>>,
    tap: Arc<Tap>,
}

impl Player {
    /// `on_change` runs on the engine's thread whenever anything but the position changed.
    pub fn new(volume: u8, on_change: impl Fn() + Send + 'static) -> Self {
        let status = Arc::new(Mutex::new(Status {
            state: State::Idle,
            tracks: Arc::default(),
            track: 0,
            position: Duration::ZERO,
            upcoming: Arc::default(),
            queued: 0,
            shuffled: false,
            repeat: Repeat::Off,
            volume,
            messages: Vec::new(),
        }));
        let tap = Arc::<Tap>::default();
        let (events, inbox) = channel();
        let mut engine = Engine {
            tracks: Arc::default(),
            queue: Queue::new(0, None, false),
            repeat: Repeat::Off,
            events: events.clone(),
            status: status.clone(),
            on_change: Box::new(on_change),
            tap: tap.clone(),
            output: None,
            output_id: 0,
            retry_output_at: None,
            deck: None,
            waiting: None,
            ready: None,
            loading: None,
            failed_preload: None,
            generation: 0,
            failures: 0,
            marks: VecDeque::new(),
            origin: (0, Duration::ZERO),
            paused: false,
            finished: true,
            jumped: false,
            volume,
        };
        std::thread::spawn(move || engine.run(inbox));
        Self {
            events,
            status,
            tap,
        }
    }

    /// Cheaper than the whole status, for progress bars.
    pub fn position(&self) -> Duration {
        self.status.lock().unwrap().position
    }

    /// What is coming out of the speakers right now.
    pub fn tap(&self) -> &Tap {
        &self.tap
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
    Loaded(u64, usize, Result<Box<dyn MediaSource>, LoadError>),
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
    repeat: Repeat,
    events: Sender<Event>,
    status: Arc<Mutex<Status>>,
    on_change: Box<dyn Fn() + Send>,
    tap: Arc<Tap>,

    output: Option<Output>,
    output_id: u64,
    retry_output_at: Option<Instant>,

    deck: Option<Deck>,
    /// The track to play as soon as its file is loaded, and where to start.
    waiting: Option<(usize, Duration)>,
    ready: Option<(usize, Box<dyn MediaSource>)>,
    loading: Option<usize>,
    failed_preload: Option<usize>,
    /// Goes up with every new queue, to tell late loads for an old one apart.
    generation: u64,
    /// Tracks in a row that could not be played.
    failures: usize,

    marks: VecDeque<Mark>,
    /// What counts as heard until the output reaches a mark.
    origin: (usize, Duration),
    paused: bool,
    finished: bool,
    /// The position changed by other means than playing.
    jumped: bool,
    volume: u8,
}

impl Engine {
    fn run(&mut self, inbox: Receiver<Event>) {
        loop {
            self.pump();
            self.preload();
            self.publish();

            // Paused or done, there is nothing to do until something happens.
            let state = self.status.lock().unwrap().state;
            let event = if matches!(state, State::Idle | State::Paused | State::Finished) {
                inbox.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                inbox.recv_timeout(TICK)
            };
            match event {
                Ok(Event::Command(command)) => self.command(command),
                Ok(Event::Loaded(generation, track, result)) if generation == self.generation => {
                    self.loaded(track, result)
                }
                Ok(Event::Loaded(..)) => {}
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
        let command = match command {
            Command::Play {
                tracks,
                start,
                shuffled,
                paused,
            } => {
                self.play(tracks, start, shuffled, paused);
                return;
            }
            Command::SetVolume(volume) => {
                self.volume = volume.min(100);
                if let Some(output) = &self.output {
                    output.set_volume(gain(self.volume));
                }
                return;
            }
            Command::SetRepeat(repeat) => {
                self.repeat = repeat;
                return;
            }
            // Everything else needs a queue.
            _ if self.tracks.is_empty() => return,
            command => command,
        };

        let (track, position) = self.heard();
        match command {
            Command::Play { .. } | Command::SetVolume(_) | Command::SetRepeat(_) => {}
            Command::Enqueue { tracks, next } => {
                self.queue.set_current(track);
                let list = Arc::make_mut(&mut self.tracks);
                let first = list.len();
                list.extend(tracks);
                if next {
                    // Each goes to the front, so the last one in comes first.
                    (first..list.len())
                        .rev()
                        .for_each(|t| self.queue.insert_next(t));
                } else {
                    (first..list.len()).for_each(|t| self.queue.insert_queued(t));
                }
                if self.deck.as_ref().is_some_and(|deck| deck.track != track) {
                    self.go_to(track, position);
                }
            }
            Command::Dequeue(gone) => {
                self.queue.set_current(track);
                self.queue.remove(gone);
                self.requeued(track, position);
            }
            Command::Move {
                track: moved,
                after,
                queued,
            } => {
                self.queue.set_current(track);
                self.queue.move_after(moved, after, queued);
                self.requeued(track, position);
            }
            Command::ClearQueue => {
                self.queue.set_current(track);
                self.queue.clear();
                self.requeued(track, position);
            }
            Command::JumpTo(target) => {
                if target < self.tracks.len() {
                    self.go_to(target, Duration::ZERO);
                    self.unpause();
                }
            }
            Command::SetPaused(paused) => {
                let at_end = self.finished && self.deck.is_none();
                if paused != self.paused || (at_end && !paused) {
                    self.command(Command::TogglePause);
                }
            }
            // At the end of the queue, play moves on if something was added, or else starts the
            // last track again.
            Command::TogglePause if self.finished && self.deck.is_none() => {
                self.go_to(self.queue.next().unwrap_or(track), Duration::ZERO);
                self.unpause();
            }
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
                match self.following() {
                    Some(next) => {
                        self.go_to(next, Duration::ZERO);
                        self.unpause();
                    }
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
                self.unpause();
            }
            Command::SeekBy(seconds) => {
                let step = Duration::from_secs(seconds.unsigned_abs());
                let target = if seconds < 0 {
                    position.saturating_sub(step)
                } else {
                    position + step
                };
                self.command(Command::SeekTo(target));
            }
            Command::SeekTo(target) => {
                let length = self.tracks[track].duration_ms;
                if length.is_some_and(|ms| target.as_millis() as i64 >= ms) {
                    self.command(Command::Next);
                } else {
                    self.go_to(track, target);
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

    fn play(&mut self, tracks: Vec<Track>, start: Option<usize>, shuffled: bool, paused: bool) {
        if tracks.is_empty() {
            return;
        }
        self.tracks = Arc::new(tracks);
        self.queue = Queue::new(self.tracks.len(), start, shuffled);
        // Indexes now mean different tracks, so nothing loaded can be reused.
        self.deck = None;
        self.ready = None;
        self.loading = None;
        self.failed_preload = None;
        self.failures = 0;
        self.generation += 1;
        self.go_to(self.queue.current(), Duration::ZERO);
        if paused {
            self.paused = true;
            if let Some(output) = &self.output {
                let _ = output.pause();
            }
        } else {
            self.unpause();
        }
    }

    fn unpause(&mut self) {
        if std::mem::take(&mut self.paused) {
            if let Some(output) = &self.output {
                if output.resume().is_err() {
                    self.reopen_output();
                }
            }
        }
    }

    /// The track that comes after the current one when moving on.
    fn following(&self) -> Option<usize> {
        self.queue.next().or_else(|| {
            let first = self.queue.first();
            first.filter(|_| self.repeat != Repeat::Off)
        })
    }

    /// The next track may already be decoding. If it's no longer next, this drops it.
    fn requeued(&mut self, track: usize, position: Duration) {
        let moved_on = self.deck.as_ref().is_none_or(|deck| deck.track != track);
        if moved_on && !self.finished {
            self.go_to(track, position);
        }
    }

    /// Drops what is queued and plays `track` from `position`.
    fn go_to(&mut self, track: usize, position: Duration) {
        if self.output.as_ref().is_some_and(|output| !output.flush()) {
            self.output = None;
        }
        self.marks.clear();
        self.origin = (track, position);
        self.jumped = true;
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
                    if self.repeat == Repeat::One && deck.decoder.seek(Duration::ZERO).is_ok() {
                        deck.block.clear();
                        deck.unmarked = Some(Duration::ZERO);
                        continue;
                    }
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
        match Output::open(rate, gain(self.volume), self.tap.clone(), on_lost) {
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
        match self.following() {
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
        if self.failures >= self.tracks.len() {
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
        let (file, events) = (self.tracks[track].clone(), self.events.clone());
        let generation = self.generation;
        std::thread::spawn(move || {
            let result = read_track(&file);
            let _ = events.send(Event::Loaded(generation, track, result));
        });
    }

    fn loaded(&mut self, track: usize, result: Result<Box<dyn MediaSource>, LoadError>) {
        if self.loading == Some(track) {
            self.loading = None;
        }
        let wanted = self.waiting.is_some_and(|(waiting, _)| waiting == track);
        match result {
            Ok(source) if wanted || self.following() == Some(track) => {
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
        if let Some(next) = self.following() {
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
        let state = if self.tracks.is_empty() {
            State::Idle
        } else if self.finished && !playing {
            State::Finished
        } else if self.paused {
            State::Paused
        } else if playing {
            State::Playing
        } else {
            State::Loading
        };

        let mut status = self.status.lock().unwrap();
        // The deck may already be on the next track while the end of this one still plays.
        let upcoming = match self.queue.upcoming() {
            rest if self.tracks.is_empty() || self.queue.current() == track => rest.to_vec(),
            rest => [&[self.queue.current()], rest].concat(),
        };
        let hidden = upcoming.len() - self.queue.upcoming().len();
        let queued = match self.queue.queued() {
            0 if hidden == 0 || !self.queue.is_queued_by_hand(self.queue.current()) => 0,
            queued => queued + hidden,
        };
        let changed = std::mem::take(&mut self.jumped)
            || status.state != state
            || status.track != track
            || status.shuffled != self.queue.is_shuffled()
            || status.repeat != self.repeat
            || status.volume != self.volume
            || *status.upcoming != upcoming
            || status.queued != queued
            || !Arc::ptr_eq(&status.tracks, &self.tracks)
            || !status.messages.is_empty();
        status.state = state;
        status.track = track;
        status.position = position;
        if changed {
            status.tracks = self.tracks.clone();
            status.upcoming = Arc::new(upcoming);
            status.queued = queued;
            status.shuffled = self.queue.is_shuffled();
            status.repeat = self.repeat;
            status.volume = self.volume;
            drop(status);
            (self.on_change)();
        }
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
