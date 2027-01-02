//! A song on its way to the speakers, and the blend from one into the next.

use std::f32::consts::FRAC_PI_2;
use std::time::Duration;

use anyhow::Result;
use symphonia::core::io::MediaSource;

use crate::decoder::Decoder;
use crate::loudness::Level;
use crate::resample::Resampler;

/// Silence at the start of a song shorter than this isn't worth skipping.
const PAUSE: i64 = 300;

/// The song being decoded. The speakers run up to a second behind it.
pub struct Deck {
    pub track: usize,
    decoder: Decoder,
    /// Only while the speakers run at another rate than the song.
    resampler: Option<(Resampler, u32)>,
    raw: Vec<f32>,
    ended: bool,
    /// Decoded samples, from `sent` on not yet handed to the output.
    pub block: Vec<f32>,
    pub sent: usize,
    /// Position the next block starts at, set until it has been marked on the output.
    pub unmarked: Option<Duration>,
    /// Where it was started, and how many frames came out since.
    start: Duration,
    frames: u64,
    level: Option<Level>,
    /// What the samples are multiplied with, and where that is headed.
    gain: f32,
    wanted_gain: f32,
}

impl Deck {
    /// Opens a song at `position`. `rate` is for joining a song of another rate.
    pub fn open(
        track: usize,
        source: Box<dyn MediaSource>,
        position: Duration,
        rate: Option<u32>,
        level: Option<Level>,
        gain: f32,
    ) -> Result<Self> {
        let mut decoder = Decoder::open(source)?;
        if !position.is_zero() {
            decoder.seek(position)?;
        }
        let rate = rate.filter(|&rate| rate != decoder.rate());
        Ok(Self {
            track,
            resampler: rate.map(|rate| (Resampler::new(decoder.rate(), rate), rate)),
            decoder,
            raw: Vec::new(),
            ended: false,
            block: Vec::new(),
            sent: 0,
            unmarked: Some(position),
            start: position,
            frames: 0,
            level,
            gain,
            wanted_gain: gain,
        })
    }

    /// Frames a second that come out.
    pub fn rate(&self) -> u32 {
        let own = self.decoder.rate();
        self.resampler.as_ref().map_or(own, |&(_, rate)| rate)
    }

    /// How far it is decoded.
    pub fn head(&self) -> Duration {
        self.start + self.time(self.frames)
    }

    fn time(&self, frames: u64) -> Duration {
        Duration::from_secs_f64(frames as f64 / self.rate() as f64)
    }

    /// Where the song can last be heard, if that is known.
    pub fn end(&self) -> Option<Duration> {
        let level = self.level.filter(|level| level.end_ms > 0)?;
        Some(Duration::from_millis(level.end_ms as u64))
    }

    /// The highest the samples can get.
    fn peak(&self) -> f32 {
        self.level.map_or(1.0, |level| level.peak) * self.wanted_gain
    }

    pub fn set_gain(&mut self, gain: f32) {
        self.wanted_gain = gain;
    }

    pub fn seek(&mut self, position: Duration) -> Result<()> {
        self.block.clear();
        self.sent = 0;
        self.ended = false;
        if let Some((resampler, _)) = &mut self.resampler {
            resampler.reset();
        }
        self.decoder.seek(position)?;
        self.unmarked = Some(position);
        self.start = position;
        self.frames = 0;
        Ok(())
    }

    /// Replaces the block with the next one. Returns false at the end of the song.
    pub fn fill(&mut self) -> Result<bool> {
        self.sent = 0;
        self.block.clear();
        match &mut self.resampler {
            None => {
                if !self.decoder.read(&mut self.block)? {
                    return Ok(false);
                }
            }
            Some((resampler, _)) => {
                while self.block.is_empty() {
                    if self.ended {
                        return Ok(false);
                    }
                    if self.decoder.read(&mut self.raw)? {
                        resampler.run(&self.raw, &mut self.block);
                    } else {
                        self.ended = true;
                        resampler.finish(&mut self.block);
                    }
                }
            }
        }
        let frames = self.block.len() / 2;
        self.frames += frames as u64;
        if self.gain != 1.0 || self.wanted_gain != 1.0 {
            // Over the whole block, so a change can't be heard as a click.
            let step = (self.wanted_gain - self.gain) / frames.max(1) as f32;
            for frame in self.block.chunks_exact_mut(2) {
                self.gain += step;
                frame[0] *= self.gain;
                frame[1] *= self.gain;
            }
            self.gain = self.wanted_gain;
        }
        Ok(true)
    }
}

/// Where a song starts when it is blended in: without the silence some have at the front.
pub fn way_in(level: Option<Level>) -> Duration {
    let start = level.map_or(0, |level| level.start_ms);
    Duration::from_millis(if start > PAUSE { start as u64 } else { 0 })
}

/// The next song fading in over the end of the current one.
pub struct Blend {
    pub next: Deck,
    at: u64,
    length: u64,
    peaks: (f32, f32),
}

/// What a mixed block holds.
pub struct Mixed {
    /// The frame from which on the next song counts as the current one, and its position then.
    pub turn: Option<(usize, Duration)>,
    /// The blend is over, and the next song goes on alone.
    pub done: bool,
}

impl Blend {
    pub fn new(current: &Deck, mut next: Deck, length: Duration) -> Self {
        // It is marked halfway through.
        next.unmarked = None;
        Self {
            peaks: (current.peak(), next.peak()),
            length: ((length.as_secs_f64() * current.rate() as f64) as u64).max(1),
            at: 0,
            next,
        }
    }

    /// How loud both songs are at a point from 0 to 1.
    ///
    /// Together they stay as loud as one alone. Where two loud songs would add up to more than
    /// the speakers can take, both are held back by just that much.
    fn shares(&self, part: f32) -> (f32, f32) {
        let (rise, fall) = (part * FRAC_PI_2).sin_cos();
        let highest = fall * self.peaks.0 + rise * self.peaks.1;
        let alone = self.peaks.0.max(self.peaks.1).max(1.0);
        let hold = (alone / highest.max(0.001)).min(1.0);
        (fall * hold, rise * hold)
    }

    /// Replaces the current song's block with a mix of both. The current song may end early.
    pub fn mix(&mut self, current: &mut Deck) -> Mixed {
        if !current.fill().unwrap_or(false) {
            current.block.clear();
            current.block.resize(2048, 0.0);
        }
        let frames = current.block.len() / 2;
        let turn = self.length / 2;
        let turns = (self.at..self.at + frames as u64).contains(&turn);
        let turn = turns.then(|| {
            let played = self.next.start + self.next.time(turn);
            ((turn - self.at) as usize, played)
        });
        for frame in current.block.chunks_exact_mut(2) {
            let part = (self.at as f32 / self.length as f32).min(1.0);
            let (old, new) = self.shares(part);
            if self.next.sent >= self.next.block.len() && !self.next.ended {
                // Only the shortest songs end during their own blend.
                self.next.ended = !self.next.fill().unwrap_or(false);
            }
            let sent = self.next.sent;
            let from = self.next.block.get(sent..sent + 2).unwrap_or(&[0.0; 2]);
            frame[0] = frame[0] * old + from[0] * new;
            frame[1] = frame[1] * old + from[1] * new;
            self.next.sent = (sent + 2).min(self.next.block.len());
            self.at += 1;
        }
        Mixed {
            turn,
            done: self.at >= self.length,
        }
    }

    /// The next song on its own, after the last mixed block.
    pub fn finish(mut self, current: Deck) -> Deck {
        let rest = self.next.block.split_off(self.next.sent);
        self.next.block = current.block;
        self.next.block.extend(rest);
        self.next.sent = 0;
        self.next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A WAV of one steady value, which shows exactly what the mix does.
    fn steady(rate: u32, frames: u32, value: f32) -> Box<dyn MediaSource> {
        let mut wav = crate::decoder::tests::counting_wav(rate, frames);
        let sample = ((value * 32767.0) as i16).to_le_bytes();
        for pair in wav[44..].chunks_exact_mut(2) {
            pair.copy_from_slice(&sample);
        }
        Box::new(Cursor::new(wav))
    }

    fn deck(track: usize, rate: u32, seconds: u32, value: f32) -> Deck {
        let source = steady(rate, rate * seconds, value);
        Deck::open(track, source, Duration::ZERO, Some(8000), None, 1.0).unwrap()
    }

    fn blend(a: Deck, b: Deck, seconds: u64) -> (Vec<f32>, Duration, Deck) {
        let mut a = a;
        let mut blend = Blend::new(&a, b, Duration::from_secs(seconds));
        let (mut heard, mut turn) = (Vec::new(), None);
        loop {
            let mixed = blend.mix(&mut a);
            if let Some((frame, position)) = mixed.turn {
                turn = Some(Duration::from_secs_f64(
                    (heard.len() + frame) as f64 / 8000.0,
                ));
                assert_eq!(turn, Some(position));
            }
            if mixed.done {
                let next = blend.finish(a);
                return (heard, turn.unwrap(), next);
            }
            heard.extend(a.block.iter().step_by(2));
        }
    }

    #[test]
    fn blends_without_getting_too_loud() {
        let (heard, turn, next) = blend(deck(0, 8000, 9, 1.0), deck(1, 8000, 9, 1.0), 4);
        assert_eq!(turn, Duration::from_secs(2));
        assert!(heard.iter().all(|s| (0.95..1.001).contains(s)));
        assert_eq!(next.track, 1);

        // Softer ones have room, so they keep their strength all the way.
        let soft = Level {
            loudness: -20.0,
            peak: 0.3,
            start_ms: 0,
            end_ms: 0,
        };
        let mut a = deck(0, 8000, 9, 0.3);
        a.level = Some(soft);
        let mut b = deck(1, 8000, 9, 0.0);
        b.level = Some(soft);
        let (heard, ..) = blend(a, b, 4);
        let middle = heard[2 * 8000] / 0.3;
        assert!((middle - 0.707).abs() < 0.01, "{middle}");
    }

    #[test]
    fn loses_nothing_of_the_next_song() {
        let (heard, _, mut next) = blend(deck(0, 8000, 9, 0.0), deck(1, 8000, 9, 0.5), 3);
        let mut rest = next.block.len() / 2;
        while next.fill().unwrap() {
            rest += next.block.len() / 2;
        }
        assert_eq!(heard.len() + rest, 9 * 8000);
        assert_eq!(next.head(), Duration::from_secs(9));
    }

    #[test]
    fn goes_on_when_the_current_song_ends_early_or_runs_at_another_rate() {
        let (heard, ..) = blend(deck(0, 8000, 1, 0.5), deck(1, 11_025, 9, 0.5), 4);
        let last = heard[heard.len() - 50];
        assert!((last - 0.5).abs() < 0.02, "{last}");
    }

    #[test]
    fn changes_its_gain_smoothly() {
        let mut deck = deck(0, 8000, 9, 0.5);
        deck.set_gain(0.5);
        deck.fill().unwrap();
        let jump = deck.block.chunks(2).map(|f| f[0]);
        let jump = jump.clone().zip(jump.skip(1)).map(|(a, b)| (a - b).abs());
        assert!(jump.fold(0.0, f32::max) < 0.002);
        deck.fill().unwrap();
        assert!((deck.block[0] - 0.25).abs() < 0.001);
    }
}
