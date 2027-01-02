//! The ten-band equalizer. What the user draws is what comes out: bands that overlap are worked
//! out against each other, and boosting turns everything down by just enough not to distort.

use std::f64::consts::PI;
use std::fmt::Write;
use std::sync::atomic::{AtomicU32, Ordering};

pub const BANDS: usize = 10;
/// Each twice as high as the one before, in Hz.
pub const FREQUENCIES: [f32; BANDS] = [
    31.5, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];
/// The most a band can be moved, in decibels.
pub const RANGE: f32 = 12.0;

/// In decibels, lowest first.
pub type Bands = [f32; BANDS];

pub const FLAT: Bands = [0.0; BANDS];

pub const PRESETS: [(&str, Bands); 12] = [
    ("Flat", FLAT),
    (
        "Bass boost",
        [6.0, 5.5, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    ),
    (
        "Deep bass",
        [9.0, 6.0, 1.5, -1.5, -1.0, 0.0, 0.0, 0.0, 0.5, 1.0],
    ),
    (
        "Hip-hop",
        [5.0, 5.0, 2.5, 1.0, -1.0, -0.5, 1.0, 1.5, 2.0, 2.5],
    ),
    (
        "Electronic",
        [5.0, 4.5, 1.5, 0.0, -2.0, 0.5, 0.5, 2.0, 4.0, 4.5],
    ),
    ("Rock", [4.0, 3.0, 1.5, 0.0, -1.0, -0.5, 1.0, 2.5, 3.5, 3.5]),
    (
        "Acoustic",
        [2.0, 2.0, 1.5, 0.5, 1.0, 1.0, 2.0, 2.5, 2.0, 1.5],
    ),
    (
        "Vocals",
        [-3.0, -3.0, -2.0, 0.0, 2.0, 3.5, 3.5, 2.5, 1.0, 0.0],
    ),
    ("Bright", [0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 2.0, 3.5, 5.0, 5.5]),
    (
        "Warm",
        [2.0, 2.5, 3.0, 2.5, 1.0, 0.0, -1.0, -2.0, -3.0, -4.0],
    ),
    (
        "Less bass",
        [-7.0, -6.0, -4.0, -2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    ),
    (
        "Late night",
        [-5.0, -4.0, -2.0, 0.0, 1.5, 2.0, 2.0, 1.0, -1.0, -2.0],
    ),
];

#[derive(Clone, Copy, Debug, Default)]
struct Shape {
    b: [f64; 3],
    a: [f64; 2],
}

impl Shape {
    /// A bell around a band's frequency. None if the rate can't hold it.
    fn bell(band: usize, decibels: f64, rate: f64) -> Option<Self> {
        const WIDTH: f64 = 1.3;
        let turn = 2.0 * PI * FREQUENCIES[band] as f64 / rate;
        if turn > PI * 0.92 {
            return None;
        }
        let height = 10f64.powf(decibels / 40.0);
        let (sin, cos) = turn.sin_cos();
        let alpha = sin / (2.0 * WIDTH);
        let a0 = 1.0 + alpha / height;
        Some(Self {
            b: [
                (1.0 + alpha * height) / a0,
                -2.0 * cos / a0,
                (1.0 - alpha * height) / a0,
            ],
            a: [-2.0 * cos / a0, (1.0 - alpha / height) / a0],
        })
    }

    /// What it does to a frequency, in decibels.
    fn at(&self, frequency: f64, rate: f64) -> f64 {
        let turn = 2.0 * PI * frequency / rate;
        let power = |c: [f64; 3]| {
            let re = c[0] + c[1] * turn.cos() + c[2] * (2.0 * turn).cos();
            let im = c[1] * turn.sin() + c[2] * (2.0 * turn).sin();
            re * re + im * im
        };
        10.0 * (power(self.b) / power([1.0, self.a[0], self.a[1]])).log10()
    }
}

/// The rate the curve is worked out at. Others differ only near the very top.
const RATE: f64 = 48_000.0;

fn response(gains: &Bands, frequency: f64) -> f64 {
    let bells = gains.iter().enumerate();
    bells
        .filter(|(_, &gain)| gain != 0.0)
        .filter_map(|(band, &gain)| Shape::bell(band, gain as f64, RATE))
        .map(|bell| bell.at(frequency, RATE))
        .sum()
}

/// What each bell has to do so that all of them together go through the points the user set.
fn fit(wanted: &Bands) -> Bands {
    let mut gains = *wanted;
    for _ in 0..24 {
        let now = FREQUENCIES.map(|frequency| response(&gains, frequency as f64) as f32);
        for band in 0..BANDS {
            let off = wanted[band] - now[band];
            gains[band] = (gains[band] + off * 0.7).clamp(-RANGE * 1.5, RANGE * 1.5);
        }
    }
    gains.map(|gain| if gain.abs() < 0.02 { 0.0 } else { gain })
}

/// Frequencies evenly spread over what can be heard, from 0 to 1.
fn frequency(part: f64) -> f64 {
    const LOWEST: f64 = 20.0;
    const HIGHEST: f64 = 20_500.0;
    LOWEST * (HIGHEST / LOWEST).powf(part)
}

/// Where a band is on the curve, from 0 to 1.
pub fn place(band: usize) -> f32 {
    let parts = (FREQUENCIES[band] as f64 / 20.0).ln() / (20_500f64 / 20.0).ln();
    parts as f32
}

/// The curve as a path in a box of 1000 by 100, with the middle at 0 dB.
pub fn curve(bands: &Bands) -> String {
    let gains = fit(bands);
    let mut path = String::with_capacity(2400);
    for i in 0..=125 {
        let part = i as f64 / 125.0;
        let height = response(&gains, frequency(part)) / (RANGE as f64 * 2.3);
        let letter = if i == 0 { 'M' } else { 'L' };
        let y = (50.0 - height * 100.0).clamp(0.0, 100.0);
        let _ = write!(path, "{letter} {:.0} {y:.2} ", part * 1000.0);
    }
    path
}

/// The settings on their way to the speakers' thread, which must never wait.
#[derive(Default)]
pub struct Tone {
    gains: [AtomicU32; BANDS],
    /// Makes room for what is boosted, in decibels.
    room: AtomicU32,
}

impl Tone {
    pub fn set(&self, bands: &Bands) {
        let gains = fit(bands);
        let parts = (0..=250).map(|i| i as f64 / 250.0);
        let highest = parts.map(|part| response(&gains, frequency(part)));
        let highest = highest.fold(0.0, f64::max) as f32;
        for (slot, gain) in self.gains.iter().zip(gains) {
            slot.store(gain.to_bits(), Ordering::Relaxed);
        }
        self.room.store((-highest).to_bits(), Ordering::Relaxed);
    }
}

/// Frames between two looks at the settings.
const STEP: u32 = 64;

/// The filters themselves. Runs on the speakers' thread, so it never allocates or waits.
pub struct Filters {
    rate: f64,
    gains: Bands,
    room: f32,
    volume: f32,
    shapes: [Shape; BANDS],
    active: [bool; BANDS],
    state: [[[f64; 2]; 2]; BANDS],
    until_look: u32,
    /// Nothing to do, which costs nothing.
    idle: bool,
}

impl Filters {
    pub fn new(rate: u32) -> Self {
        Self {
            rate: rate as f64,
            gains: FLAT,
            room: 0.0,
            volume: 1.0,
            shapes: Default::default(),
            active: [false; BANDS],
            state: Default::default(),
            until_look: 0,
            idle: true,
        }
    }

    pub fn reset(&mut self) {
        self.state = Default::default();
    }

    pub fn run(&mut self, tone: &Tone, frame: [f32; 2]) -> [f32; 2] {
        if self.until_look == 0 {
            self.look(tone);
            self.until_look = STEP;
        }
        self.until_look -= 1;
        if self.idle {
            return frame;
        }
        let mut frame = frame.map(|sample| (sample * self.volume) as f64);
        for band in 0..BANDS {
            if !self.active[band] {
                continue;
            }
            let Shape { b, a } = self.shapes[band];
            for (x, [s1, s2]) in frame.iter_mut().zip(&mut self.state[band]) {
                let y = b[0] * *x + *s1;
                *s1 = b[1] * *x - a[0] * y + *s2;
                *s2 = b[2] * *x - a[1] * y;
                *x = y;
            }
        }
        frame.map(|sample| sample as f32)
    }

    /// Moves a little closer to the settings, so a change glides instead of clicking.
    fn look(&mut self, tone: &Tone) {
        let read = |slot: &AtomicU32| f32::from_bits(slot.load(Ordering::Relaxed));
        let glide = |now: f32, wanted: f32| {
            let next = now + (wanted - now) * 0.08;
            if (next - wanted).abs() < 0.01 {
                wanted
            } else {
                next
            }
        };
        let room = glide(self.room, read(&tone.room));
        if room != self.room {
            self.room = room;
            self.volume = 10f32.powf(room / 20.0);
        }
        let mut busy = room != 0.0;
        for band in 0..BANDS {
            let gain = glide(self.gains[band], read(&tone.gains[band]));
            if gain != self.gains[band] {
                self.gains[band] = gain;
                let bell = Shape::bell(band, gain as f64, self.rate);
                self.active[band] = gain != 0.0 && bell.is_some();
                self.shapes[band] = bell.unwrap_or_default();
                if !self.active[band] {
                    self.state[band] = Default::default();
                }
            }
            busy |= self.active[band];
            for state in self.state[band].iter_mut().flatten() {
                // Numbers this small make processors crawl.
                if state.abs() < 1e-15 {
                    *state = 0.0;
                }
            }
        }
        self.idle = !busy;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_curve_goes_through_the_points() {
        for (name, bands) in PRESETS {
            let gains = fit(&bands);
            for (band, frequency) in FREQUENCIES.into_iter().enumerate() {
                let got = response(&gains, frequency as f64) as f32;
                assert!(
                    (got - bands[band]).abs() < 0.3,
                    "{name} at {frequency}: {got}"
                );
            }
        }
        assert_eq!(fit(&FLAT), FLAT);
        assert!(curve(&FLAT).starts_with("M 0 50.00 L 8 50.00"));
    }

    /// Runs a tone through and returns how much stronger it got, in decibels, and its peak.
    fn through(tone: &Tone, frequency: f32, rate: u32) -> (f32, f32) {
        let mut filters = Filters::new(rate);
        let turn = std::f32::consts::TAU * frequency / rate as f32;
        let (mut power, mut peak) = (0.0f32, 0.0f32);
        let (settle, frames) = (rate, rate);
        for i in 0..settle + frames {
            let [left, right] = filters.run(tone, [(turn * i as f32).sin(); 2]);
            assert_eq!(left, right);
            if i >= settle {
                power += left * left;
                peak = peak.max(left.abs());
            }
        }
        (10.0 * (power / frames as f32 * 2.0).log10(), peak)
    }

    #[test]
    fn does_what_the_curve_says_and_never_goes_over() {
        for bands in [PRESETS[1].1, PRESETS[2].1, [12.0; BANDS]] {
            let tone = Tone::default();
            tone.set(&bands);
            let room = f32::from_bits(tone.room.load(Ordering::Relaxed));
            for band in [0, 1, 5, 8] {
                let (got, peak) = through(&tone, FREQUENCIES[band], 48_000);
                assert!(
                    (got - bands[band] - room).abs() < 0.5,
                    "{band}: {got} {room}"
                );
                assert!(peak < 1.02, "{peak}");
            }
        }
        // A rate too low for the highest bands just does without them.
        let tone = Tone::default();
        tone.set(&PRESETS[8].1);
        assert!(through(&tone, 1000.0, 22_050).1 < 1.02);
    }

    #[test]
    fn flat_changes_nothing() {
        let (tone, mut filters) = (Tone::default(), Filters::new(44_100));
        for i in 0..1000 {
            let frame = [i as f32 * 0.001, -0.3];
            assert_eq!(filters.run(&tone, frame), frame);
        }
        // And it glides back to doing nothing at all.
        let settle = |filters: &mut Filters, tone: &Tone| {
            for _ in 0..50_000 {
                filters.run(tone, [0.5; 2]);
            }
        };
        tone.set(&PRESETS[1].1);
        settle(&mut filters, &tone);
        assert!(!filters.idle);
        tone.set(&FLAT);
        settle(&mut filters, &tone);
        assert!(filters.idle);
    }
}
