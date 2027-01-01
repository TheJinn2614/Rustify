//! Turns the sound being played into levels for the ring on the home page and the cover screen's
//! wave.

use std::f32::consts::TAU;
use std::rc::Rc;

use slint::{Model, ModelRc, VecModel};

/// The right half of the ring. The left half mirrors it.
const BANDS: usize = 32;
const LOWEST: f32 = 45.0;
const HIGHEST: f32 = 9000.0;
/// Close enough for drawing, whatever the real rate is.
const RATE: f32 = 44_100.0;

pub struct Visualizer {
    levels: [f32; BANDS],
    bars: Rc<VecModel<f32>>,
    /// Fades a stretch of sound in and out, so its edges don't sound like a click.
    window: Vec<f32>,
}

impl Visualizer {
    pub fn new() -> Self {
        Self {
            levels: [0.0; BANDS],
            bars: Rc::new(VecModel::from(vec![0.0; BANDS * 2])),
            window: Vec::new(),
        }
    }

    pub fn model(&self) -> ModelRc<f32> {
        self.bars.clone().into()
    }

    pub fn is_still(&self) -> bool {
        self.levels.iter().all(|&level| level == 0.0)
    }

    pub fn levels(&self) -> &[f32] {
        &self.levels
    }

    /// How strong the beat is, from 0 to 1.
    pub fn bass(&self) -> f32 {
        self.levels[..6].iter().sum::<f32>() / 6.0
    }

    /// Without samples the bars sink back down. `ring` is whether the bars are on screen.
    /// `seconds` is the time since the last update, so the speed doesn't depend on it.
    pub fn update(&mut self, samples: Option<Vec<f32>>, seconds: f32, ring: bool) {
        let samples = samples.map(|mut samples| {
            if self.window.len() != samples.len() {
                let length = samples.len() as f32;
                let fade = |i| 0.5 - 0.5 * (TAU * i as f32 / length).cos();
                self.window = (0..samples.len()).map(fade).collect();
            }
            for (sample, fade) in samples.iter_mut().zip(&self.window) {
                *sample *= fade;
            }
            samples
        });
        // The speeds were picked at 30 updates a second.
        let steps = (seconds * 30.0).clamp(0.1, 4.0);
        let (rise, fall) = (1.0 - 0.3f32.powf(steps), 0.84f32.powf(steps));
        for band in 0..BANDS {
            let now = samples
                .as_ref()
                .map_or(0.0, |samples| loudness(samples, band));
            let level = &mut self.levels[band];
            // Up fast, down slowly.
            *level = if now > *level {
                *level + (now - *level) * rise
            } else {
                *level * fall
            };
            if *level < 0.01 {
                *level = 0.0;
            }
            if !ring {
                continue;
            }
            for bar in [band, BANDS * 2 - 1 - band] {
                if self.bars.row_data(bar) != Some(*level) {
                    self.bars.set_row_data(bar, *level);
                }
            }
        }
    }
}

/// How strong one frequency band is in windowed samples, from 0 to 1, using the Goertzel algorithm.
fn loudness(samples: &[f32], band: usize) -> f32 {
    let frequency = LOWEST * (HIGHEST / LOWEST).powf(band as f32 / (BANDS - 1) as f32);
    let turn = 2.0 * (TAU * frequency / RATE).cos();
    let (mut last, mut before) = (0.0f32, 0.0f32);
    let length = samples.len() as f32;
    for sample in samples {
        let next = sample + turn * last - before;
        before = last;
        last = next;
    }
    let power = (last * last + before * before - turn * last * before).max(0.0);
    let amplitude = power.sqrt() * 4.0 / length;
    // Music has far less energy up high, so lift it to keep the whole ring moving.
    let lift = 1.0 + 3.0 * band as f32 / BANDS as f32;
    let decibels = 20.0 * (amplitude * lift).max(1e-6).log10();
    ((decibels + 52.0) / 46.0).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hears_a_tone_in_its_own_band() {
        let tone: Vec<f32> = (0..2048)
            .map(|i| {
                let window = 0.5 - 0.5 * (TAU * i as f32 / 2048.0).cos();
                (TAU * 1000.0 * i as f32 / RATE).sin() * 0.5 * window
            })
            .collect();
        let levels: Vec<f32> = (0..BANDS).map(|band| loudness(&tone, band)).collect();
        let loudest = (0..BANDS)
            .max_by(|&a, &b| levels[a].total_cmp(&levels[b]))
            .unwrap();
        let frequency = LOWEST * (HIGHEST / LOWEST).powf(loudest as f32 / (BANDS - 1) as f32);
        assert!((850.0..1200.0).contains(&frequency), "{frequency}");
        assert_eq!(loudness(&[0.0; 2048], 5), 0.0);
    }

    #[test]
    fn settles_when_the_music_stops() {
        let mut visualizer = Visualizer::new();
        let sound = (0..2048).map(|i| (i as f32 * 0.1).sin()).collect();
        visualizer.update(Some(sound), 0.033, true);
        assert!(!visualizer.is_still());
        for _ in 0..60 {
            visualizer.update(None, 0.033, true);
        }
        assert!(visualizer.is_still());
    }
}
