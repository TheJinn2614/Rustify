//! The cover screen: what it shows, how it moves, and when it goes to sleep.

use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Timer};

use super::catalogue::artist_name;
use super::{run_while, ui, with_app, App, FADED_OUT};
use crate::covers::{self, Key};
use crate::theme::Rgb;
use crate::{stage, window};

/// Without moving the mouse for this long, everything but the art fades away.
const SLEEP_AFTER: Duration = Duration::from_secs(3);
/// How long the old song's name takes to fade out.
const TEXT_FADE: Duration = Duration::from_millis(260);

pub struct StageView {
    frames: Timer,
    watch: Timer,
    swap: Timer,
    drop: Timer,
    /// Milliseconds between frames.
    every: u64,
    /// When the last frame was drawn.
    last: Instant,
    /// Seconds of movement so far, which is where everything is.
    time: f32,
    /// How fast it moves, easing to a stop when the music does.
    flow: f32,
    /// Falls and rises with the music.
    pulse: f32,
    pointer: Option<(i32, i32)>,
    moved: Instant,
    /// The song its pictures are of.
    song: Option<i64>,
    /// The song its text names.
    named: Option<i64>,
    wave: String,
    keeps_screen_on: bool,
    /// The background's colours as they are on screen, for the title bar to go along with.
    mist: Vec<u8>,
    /// What the title bar looks like, and when it last changed.
    bar: Option<[f32; 3]>,
    bar_at: Instant,
}

impl StageView {
    pub fn new() -> Self {
        Self {
            frames: Timer::default(),
            watch: Timer::default(),
            swap: Timer::default(),
            drop: Timer::default(),
            every: 0,
            last: Instant::now(),
            time: 0.0,
            flow: 0.0,
            pulse: 0.0,
            pointer: None,
            moved: Instant::now(),
            song: None,
            named: None,
            wave: String::new(),
            keeps_screen_on: false,
            mist: Vec::new(),
            bar: None,
            bar_at: Instant::now(),
        }
    }
}

impl App {
    pub(super) fn stage_is_open(&self) -> bool {
        self.state().get_stage() != ui::StageMode::Off
    }

    /// Opens the screen in one mode, switches between them, or closes it from the same one.
    pub(super) fn toggle_stage(&mut self, mode: ui::StageMode) {
        if self.state().get_stage() == mode {
            self.close_stage();
            return;
        }
        let was_open = self.stage_is_open();
        if !was_open {
            self.stage.named = None;
        }
        self.stage.moved = Instant::now();
        let state = self.state();
        state.set_stage(mode);
        state.set_stage_asleep(false);
        if !was_open {
            // Or the last closing would take the new pictures away.
            self.stage.swap.stop();
            state.set_stage_grain(Image::from_rgba8(covers::to_rgba_buffer(&stage::grain())));
            self.stage.song = None;
            self.stage.last = Instant::now();
            self.draw_frame();
            self.dress_stage();
        }
        self.want_lyrics();
        self.update_timers();
    }

    pub(super) fn close_stage(&mut self) {
        self.state().set_stage(ui::StageMode::Off);
        self.state().set_stage_asleep(false);
        self.set_fullscreen(false);
        self.stage.song = None;
        self.stage.bar = None;
        self.stage.mist = Vec::new();
        self.colour_title_bar();
        self.update_timers();
        // The pictures take a few megabytes, so they go once the screen has faded out.
        self.stage.swap.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(800),
            || with_app(App::empty_stage),
        );
    }

    fn empty_stage(&mut self) {
        self.tidy_soon();
        let state = self.state();
        state.set_stage_a(ui::StageArt::default());
        state.set_stage_b(ui::StageArt::default());
        state.set_stage_grain(Image::default());
        self.clear_lyrics();
    }

    pub(super) fn set_fullscreen(&mut self, on: bool) {
        if self.state().get_stage_fullscreen() != on {
            self.state().set_stage_fullscreen(on);
            self.ui.window().set_fullscreen(on);
        }
    }

    pub(super) fn toggle_fullscreen(&mut self) {
        if self.stage_is_open() {
            self.set_fullscreen(!self.state().get_stage_fullscreen());
            self.stir_stage();
        }
    }

    /// Gets the current song's pictures if they aren't up yet.
    pub(super) fn dress_stage(&mut self) {
        if !self.stage_is_open() {
            return;
        }
        let song = self.current.as_ref().map(|track| track.id);
        if song == self.stage.song && song.is_some() {
            return;
        }
        match &self.current {
            Some(track) => self.covers.worker().stage(track.clone()),
            None => self.close_stage(),
        }
    }

    /// The current song's pictures changed.
    pub(super) fn redress_stage(&mut self, key: &Key) {
        if self.stage.song.map(Key::Song).as_ref() == Some(key) {
            self.stage.song = None;
            self.dress_stage();
        }
    }

    pub(super) fn stage_arrived(&mut self, song: i64, art: covers::Stage) {
        if !self.stage_is_open() || self.current.as_ref().map(|track| track.id) != Some(song) {
            return;
        }
        self.stage.song = Some(song);
        self.stage.mist = art.mist.as_bytes().to_vec();
        let art = ui::StageArt {
            cover: art.cover.map(Image::from_rgb8).unwrap_or_default(),
            mist: Image::from_rgb8(art.mist),
            cloud: Image::from_rgba8(art.cloud),
            glow: Image::from_rgba8(art.glow),
            accent: art.accent.to_slint(),
            seed: song as i32 * 47,
        };
        let state = self.state();
        let shows_b = state.get_stage_shows_b();
        if self.stage.named.is_none() {
            // Nothing to fade from.
            state.set_stage_a(art.clone());
            state.set_stage_b(art);
            self.name_stage();
            return;
        }
        // On the hidden layer, which then fades in over the other.
        if shows_b {
            state.set_stage_a(art);
        } else {
            state.set_stage_b(art);
        }
        state.set_stage_shows_b(!shows_b);
        self.stage
            .drop
            .start(slint::TimerMode::SingleShot, FADED_OUT, || {
                with_app(App::drop_old_art)
            });
        // A sharper cover for the same song leaves the text alone.
        if self.stage.named != Some(song) {
            state.set_stage_text(false);
            self.stage
                .swap
                .start(slint::TimerMode::SingleShot, TEXT_FADE, || {
                    with_app(App::name_stage)
                });
        }
    }

    /// The song that faded out doesn't need its pictures any more.
    fn drop_old_art(&mut self) {
        let state = self.state();
        if state.get_stage_shows_b() {
            state.set_stage_a(ui::StageArt::default());
        } else {
            state.set_stage_b(ui::StageArt::default());
        }
    }

    fn name_stage(&mut self) {
        let state = self.ui.global::<ui::App>();
        if let Some(track) = &self.current {
            self.stage.named = Some(track.id);
            state.set_stage_title(track.title.as_str().into());
            state.set_stage_artist(artist_name(track).into());
        }
        state.set_stage_text(true);
        self.want_lyrics();
    }

    /// The mouse moved, so the controls come back.
    pub(super) fn stir_stage(&mut self) {
        self.stage.moved = Instant::now();
        if self.state().get_stage_asleep() {
            self.state().set_stage_asleep(false);
        }
    }

    pub(super) fn update_stage_timers(&mut self, visible: bool, playing: bool) {
        let open = self.stage_is_open() && visible;
        let moving = open
            && (playing
                || !self.visualizer.is_still()
                || self.stage.pulse > 0.01
                || self.stage.flow > 0.02);
        if moving && !self.stage.frames.running() {
            // Or the time spent paused would pass in one jump.
            self.stage.last = Instant::now();
        }
        // Next to a game or other work it makes do with half the frames.
        let every = if window::is_in_front(self.ui.window()) {
            16
        } else {
            33
        };
        if self.stage.every != every {
            self.stage.every = every;
            self.stage.frames.stop();
        }
        run_while(moving, &self.stage.frames, every, |app| {
            app.draw_frame();
            if !app.state().get_playing() {
                app.update_timers();
            }
        });
        run_while(open, &self.stage.watch, 250, App::watch_pointer);

        let awake = open && playing && self.state().get_stage_fullscreen();
        if awake != self.stage.keeps_screen_on {
            self.stage.keeps_screen_on = awake;
            window::keep_screen_on(awake);
        }
    }

    fn watch_pointer(&mut self) {
        // Buttons swallow the mouse, so its position says more than the events do.
        let pointer = window::pointer_over(self.ui.window());
        if pointer != self.stage.pointer {
            let entered_or_moved = pointer.is_some();
            self.stage.pointer = pointer;
            if entered_or_moved {
                self.stir_stage();
            }
        }
        self.follow_title_bar();
        let editing = self.state().get_lyrics_editing() || self.state().get_sound_open();
        if self.stage.moved.elapsed() > SLEEP_AFTER && !editing && !self.state().get_stage_asleep()
        {
            self.state().set_stage_asleep(true);
        }
        self.update_timers();
    }

    /// Keeps the title bar in the colour of what moves below it.
    fn follow_title_bar(&mut self) {
        /// Often enough to look smooth in something this slow.
        const EVERY: Duration = Duration::from_millis(90);
        let passed = self.stage.bar_at.elapsed();
        if !self.stage_is_open() || self.stage.mist.is_empty() || passed < EVERY {
            return;
        }
        self.stage.bar_at = Instant::now();
        let size = self.ui.window().size();
        let size = size.to_logical(self.ui.window().scale_factor());
        let wanted = stage::top(&self.stage.mist, (size.width, size.height), self.stage.time);
        let wanted = wanted.0.map(f32::from);
        // Glides over along with a new song's picture.
        let step = (passed.as_secs_f32() * 3.5).min(1.0);
        let before = self.stage.bar.unwrap_or(wanted);
        let now = std::array::from_fn(|i| before[i] + (wanted[i] - before[i]) * step);
        let round = |colour: [f32; 3]| Rgb(colour.map(|c| c.round() as u8));
        if self.stage.bar.map(round) != Some(round(now)) {
            window::colour_title_bar(self.ui.window(), round(now), Rgb([255; 3]));
        }
        self.stage.bar = Some(now);
    }

    fn draw_frame(&mut self) {
        let now = Instant::now();
        // After a hiccup it carries on where it was, without a jump.
        let passed = (now - self.stage.last).as_secs_f32().min(0.1);
        self.stage.last = now;
        let playing = self.state().get_playing();
        let samples = playing.then(|| self.player.tap().read());
        self.visualizer.update(samples, passed, false);

        let moves = self.settings.stage_motion && self.settings.animations;
        let flow = if playing && moves { 1.0 } else { 0.0 };
        self.stage.flow += (flow - self.stage.flow) * (1.6 * passed).min(1.0);
        self.stage.time += passed * self.stage.flow;
        let beat = if playing { self.visualizer.bass() } else { 0.0 };
        let speed = if beat > self.stage.pulse { 9.0 } else { 2.6 };
        self.stage.pulse += (beat - self.stage.pulse) * (speed * passed).min(1.0);

        self.follow_lyrics();
        self.follow_title_bar();
        let state = self.ui.global::<ui::App>();
        state.set_stage_time(self.stage.time);
        state.set_stage_pulse(self.stage.pulse);
        if self.settings.visualizer {
            let levels = self.visualizer.levels();
            stage::wave(levels, self.stage.time, 1.0, &mut self.stage.wave);
            state.set_stage_wave(self.stage.wave.as_str().into());
            stage::wave(levels, self.stage.time + 9.0, 0.62, &mut self.stage.wave);
            state.set_stage_wave_low(self.stage.wave.as_str().into());
        }
    }
}
