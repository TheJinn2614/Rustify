//! Measures how loud songs are, so they can all be played equally loud. The method is the one
//! broadcasters and streaming services use (ITU-R BS.1770).
//!
//! Songs are only ever turned up or down as a whole, and never so far up that they would distort.

use std::collections::HashMap;
use std::f64::consts::PI;
use std::fs::File;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use symphonia::core::io::MediaSource;

use crate::db::Track;
use crate::decoder::Decoder;
use crate::{memory, volume};

/// What nothing but silence measures as.
const SILENCE: f32 = -70.0;
/// The most a quiet song is turned up, in decibels. More would only bring out its hiss.
const MOST_UP: f32 = 12.0;
/// The highest a song may reach. A little below the limit, as the waves between two samples can
/// go higher than the samples themselves.
const CEILING: f32 = 0.89;
/// Quieter than this counts as the silence before or after a song.
const AUDIBLE: f32 = 0.004;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Level {
    /// In LUFS. Loud modern songs are around -8, quiet ones below -18.
    pub loudness: f32,
    /// The highest sample. Lossy files can go above 1.
    pub peak: f32,
    /// Where the song can first and last be heard, in milliseconds.
    pub start_ms: i64,
    pub end_ms: i64,
}

impl Level {
    /// What to multiply the song with to make it this loud.
    pub fn gain(&self, target: f32) -> f32 {
        let wanted = 10f32.powf((target - self.loudness).min(MOST_UP) / 20.0);
        wanted.min(CEILING / self.peak.max(0.01))
    }
}

/// One of the two filters that make the measurement hear like an ear.
#[derive(Clone, Copy)]
struct Filter {
    b: [f64; 3],
    a: [f64; 2],
    state: [[f64; 2]; 2],
}

impl Filter {
    /// Lifts the highs, as the head does.
    fn head(rate: f64) -> Self {
        let k = (PI * 1681.974450955533 / rate).tan();
        let q = 0.7071752369554196;
        let high = 10f64.powf(3.999843853973347 / 20.0);
        let middle = high.powf(0.4996667741545416);
        let a0 = 1.0 + k / q + k * k;
        Self {
            b: [
                (high + middle * k / q + k * k) / a0,
                2.0 * (k * k - high) / a0,
                (high - middle * k / q + k * k) / a0,
            ],
            a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
            state: [[0.0; 2]; 2],
        }
    }

    /// Takes out the lowest bass, which is hardly heard.
    fn lows(rate: f64) -> Self {
        let k = (PI * 38.13547087602444 / rate).tan();
        let q = 0.5003270373238773;
        let a0 = 1.0 + k / q + k * k;
        Self {
            b: [1.0, -2.0, 1.0],
            a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
            state: [[0.0; 2]; 2],
        }
    }

    fn run(&mut self, channel: usize, x: f64) -> f64 {
        let [s1, s2] = &mut self.state[channel];
        let y = self.b[0] * x + *s1;
        *s1 = self.b[1] * x - self.a[0] * y + *s2;
        *s2 = self.b[2] * x - self.a[1] * y;
        y
    }
}

struct Meter {
    rate: u32,
    filters: [Filter; 2],
    /// Energy of each tenth of a second.
    steps: Vec<f32>,
    energy: f64,
    step_peak: f32,
    frames: u32,
    peak: f32,
    first: Option<usize>,
    last: usize,
}

impl Meter {
    fn new(rate: u32) -> Self {
        Self {
            rate,
            filters: [Filter::head(rate as f64), Filter::lows(rate as f64)],
            steps: Vec::new(),
            energy: 0.0,
            step_peak: 0.0,
            frames: 0,
            peak: 0.0,
            first: None,
            last: 0,
        }
    }

    fn hear(&mut self, samples: &[f32]) {
        for frame in samples.chunks_exact(2) {
            for (channel, &sample) in frame.iter().enumerate() {
                self.step_peak = self.step_peak.max(sample.abs());
                let heard = self.filters[0].run(channel, sample as f64);
                let heard = self.filters[1].run(channel, heard);
                self.energy += heard * heard;
            }
            self.frames += 1;
            if self.frames >= self.rate / 10 {
                self.end_step();
            }
        }
    }

    fn end_step(&mut self) {
        if self.step_peak > AUDIBLE {
            self.first.get_or_insert(self.steps.len());
            self.last = self.steps.len() + 1;
        }
        self.peak = self.peak.max(self.step_peak);
        self.steps
            .push((self.energy / self.frames.max(1) as f64) as f32);
        (self.energy, self.step_peak, self.frames) = (0.0, 0.0, 0);
    }

    fn level(mut self) -> Level {
        if self.frames > 0 {
            self.end_step();
        }
        // Blocks of 0.4 seconds that overlap. Quiet ones don't count, or an intro would make a
        // loud song seem softer than it is.
        let blocks: Vec<f64> = if self.steps.len() < 4 {
            let sum: f32 = self.steps.iter().sum();
            vec![sum as f64 / self.steps.len().max(1) as f64]
        } else {
            let sums = self.steps.windows(4).map(|w| w.iter().sum::<f32>() as f64);
            sums.map(|sum| sum / 4.0).collect()
        };
        let mean = |least: f64| {
            let loud = blocks.iter().filter(|&&block| block > least);
            let (sum, count) = loud.fold((0.0, 0), |(sum, n), block| (sum + block, n + 1));
            (count > 0).then(|| sum / count as f64)
        };
        let of = |energy: f64| -0.691 + 10.0 * energy.log10();
        let gate = 10f64.powf((SILENCE as f64 + 0.691) / 10.0);
        let loudness = mean(gate)
            .and_then(|all| mean((all / 10.0).max(gate)))
            .map_or(SILENCE, |energy| (of(energy) as f32).max(SILENCE));
        Level {
            loudness,
            peak: self.peak,
            start_ms: self.first.unwrap_or(0) as i64 * 100,
            end_ms: self.last as i64 * 100,
        }
    }
}

/// Listens to a whole song. `rest` runs now and then, and ends it early by returning false.
pub fn measure(
    source: Box<dyn MediaSource>,
    mut rest: impl FnMut() -> bool,
) -> Result<Option<Level>> {
    let mut decoder = Decoder::open(source)?;
    let mut meter = Meter::new(decoder.rate());
    let mut block = Vec::new();
    let mut blocks = 0u32;
    while decoder.read(&mut block)? {
        meter.hear(&block);
        blocks += 1;
        if blocks.is_multiple_of(64) && !rest() {
            return Ok(None);
        }
    }
    Ok(Some(meter.level()))
}

/// A good guess from a few short stretches, for a song that is wanted right now.
pub fn glance(source: Box<dyn MediaSource>, length: Option<i64>) -> Result<Level> {
    const STRETCH: u32 = 3;
    let mut decoder = Decoder::open(source)?;
    let Some(length) = length.filter(|&ms| ms > 30_000) else {
        bail!("too short to guess");
    };
    let mut meter = Meter::new(decoder.rate());
    let mut block = Vec::new();
    for part in [0.25, 0.45, 0.65, 0.8] {
        decoder.seek(Duration::from_millis((length as f64 * part) as u64))?;
        let mut left = (decoder.rate() * STRETCH) as i64;
        while left > 0 && decoder.read(&mut block)? {
            meter.hear(&block);
            left -= block.len() as i64 / 2;
        }
    }
    let level = meter.level();
    Ok(Level {
        // It may well get higher elsewhere.
        peak: level.peak.max(1.0),
        start_ms: 0,
        end_ms: length,
        ..level
    })
}

/// How loud songs are, by track ID. Shared between everything that plays or measures.
#[derive(Default)]
pub struct Levels {
    known: Mutex<HashMap<i64, Known>>,
}

#[derive(Clone, Copy)]
struct Known {
    /// Of this version of the file.
    mtime: i64,
    /// None if it can't be measured.
    level: Option<Level>,
    guessed: bool,
}

impl Levels {
    pub fn get(&self, track: &Track) -> Option<Level> {
        let known = self.known.lock().unwrap();
        let known = known.get(&track.id).filter(|k| k.mtime == track.mtime);
        known.and_then(|known| known.level)
    }

    /// Whether there is anything left to find out about it.
    pub fn is_settled(&self, track: &Track) -> bool {
        let known = self.known.lock().unwrap();
        let known = known.get(&track.id);
        known.is_some_and(|known| known.mtime == track.mtime && !known.guessed)
    }

    pub fn put(&self, id: i64, mtime: i64, level: Option<Level>) {
        let known = Known {
            mtime,
            level,
            guessed: false,
        };
        self.known.lock().unwrap().insert(id, known);
    }

    pub fn guess(&self, track: &Track, level: Level) {
        let known = Known {
            mtime: track.mtime,
            level: Some(level),
            guessed: true,
        };
        self.known.lock().unwrap().entry(track.id).or_insert(known);
    }
}

/// Measures the library in the background, out of the way of everything else.
pub struct Leveler {
    jobs: Sender<Vec<Track>>,
    stop: Arc<AtomicBool>,
}

impl Leveler {
    /// `done` gets each song's ID, the version of its file and what came out.
    pub fn new(
        levels: Arc<Levels>,
        done: impl Fn(i64, i64, Option<Level>) + Send + 'static,
    ) -> Self {
        let (jobs, inbox) = channel::<Vec<Track>>();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            memory::step_back();
            while let Ok(mut tracks) = inbox.recv() {
                let mut drives = volume::online();
                while let Some(track) = tracks.pop() {
                    // Newer wishes replace older ones.
                    if let Some(newer) = inbox.try_iter().last() {
                        tracks = newer;
                        drives = volume::online();
                        continue;
                    }
                    if levels.is_settled(&track) {
                        continue;
                    }
                    let Some(drive) = drives.get(&track.volume) else {
                        continue;
                    };
                    let Ok(file) = File::open(drive.join(&track.rel_path)) else {
                        continue;
                    };
                    let mut since = Instant::now();
                    let rest = || {
                        // As much rest as work, so it never takes more than half a core.
                        std::thread::sleep(since.elapsed().min(Duration::from_millis(200)));
                        since = Instant::now();
                        !stopped.load(Ordering::Relaxed)
                    };
                    let level = match measure(Box::new(file), rest) {
                        Ok(Some(level)) => Some(level),
                        Ok(None) => return,
                        Err(_) => None,
                    };
                    levels.put(track.id, track.mtime, level);
                    done(track.id, track.mtime, level);
                }
            }
        });
        Self { jobs, stop }
    }

    /// Replaces what is left to do. The last ones come first.
    pub fn measure(&self, tracks: Vec<Track>) {
        let _ = self.jobs.send(tracks);
    }
}

impl Drop for Leveler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn tone(rate: u32, seconds: f32, height: f32) -> Vec<f32> {
        let frames = (rate as f32 * seconds) as usize;
        let wave = (0..frames).map(|i| (TAU * 997.0 * i as f32 / rate as f32).sin() * height);
        wave.flat_map(|s| [s, s]).collect()
    }

    fn level(rate: u32, samples: &[f32]) -> Level {
        let mut meter = Meter::new(rate);
        meter.hear(samples);
        meter.level()
    }

    #[test]
    fn agrees_with_the_standard() {
        // A full-scale tone on one side is -3.01 by definition, so on both it is 0.
        for rate in [44_100, 48_000, 22_050] {
            let found = level(rate, &tone(rate, 5.0, 1.0)).loudness;
            assert!(found.abs() < 0.1, "{rate}: {found}");
        }
        let soft = level(48_000, &tone(48_000, 5.0, 0.1)).loudness;
        assert!((soft + 20.0).abs() < 0.1, "{soft}");
    }

    #[test]
    fn ignores_quiet_stretches_and_finds_where_a_song_is() {
        let quiet = tone(48_000, 1.0, 0.0);
        let song = [quiet.clone(), tone(48_000, 4.0, 0.5), quiet].concat();
        let found = level(48_000, &song);
        assert!((found.loudness + 6.0).abs() < 0.5, "{}", found.loudness);
        assert_eq!((found.start_ms, found.end_ms), (1000, 5000));
        assert!((found.peak - 0.5).abs() < 0.01);

        let nothing = level(48_000, &[0.0; 9600]);
        assert_eq!(nothing.loudness, SILENCE);
    }

    #[test]
    fn never_turns_a_song_up_into_distortion() {
        let level = |loudness, peak| Level {
            loudness,
            peak,
            start_ms: 0,
            end_ms: 0,
        };
        let down = level(-8.0, 1.0).gain(-14.0);
        assert!((down - 0.501).abs() < 0.001);
        // Quiet on the whole but with a high peak, so there is no room.
        assert!(level(-20.0, 0.95).gain(-14.0) <= CEILING / 0.95);
        for loudness in [-70.0, -30.0, -14.0, -5.0] {
            for peak in [0.0, 0.2, 1.0, 1.3] {
                assert!(level(loudness, peak).gain(-11.0) * peak <= CEILING + 0.001);
            }
        }
        assert!(level(-70.0, 0.01).gain(-14.0) < 4.0);
    }
}
