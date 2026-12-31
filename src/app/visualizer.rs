//! Turns the sound being played into bar heights for the ring on the home page.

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
}

impl Visualizer {
    pub fn new() -> Self {
        Self {
            levels: [0.0; BANDS],
            bars: Rc::new(VecModel::from(vec![0.0; BANDS * 2])),
        }
    }

    pub fn model(&self) -> ModelRc<f32> {
        self.bars.clone().into()
    }

    pub fn is_still(&self) -> bool {
        self.levels.iter().all(|&level| level == 0.0)
    }

    /// Without samples the bars sink back down.
    pub fn update(&mut self, samples: Option<Vec<f32>>) {
        for band in 0..BANDS {
            let now = samples
                .as_ref()
                .map_or(0.0, |samples| loudness(samples, band));
            let level = &mut self.levels[band];
            // Up fast, down slowly.
            *level = if now > *level {
                *level + (now - *level) * 0.7
            } else {
                *level * 0.84
            };
            if *level < 0.01 {
                *level = 0.0;
            }
            for bar in [band, BANDS * 2 - 1 - band] {
                if self.bars.row_data(bar) != Some(*level) {
                    self.bars.set_row_data(bar, *level);
                }
            }
        }
    }
}

/// How strong one frequency band is, from 0 to 1, using the Goertzel algorithm.
fn loudness(samples: &[f32], band: usize) -> f32 {
    let frequency = LOWEST * (HIGHEST / LOWEST).powf(band as f32 / (BANDS - 1) as f32);
    let turn = 2.0 * (TAU * frequency / RATE).cos();
    let (mut last, mut before) = (0.0f32, 0.0f32);
    let length = samples.len() as f32;
    for (i, sample) in samples.iter().enumerate() {
        let window = 0.5 - 0.5 * (TAU * i as f32 / length).cos();
        let next = sample * window + turn * last - before;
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
            .map(|i| (TAU * 1000.0 * i as f32 / RATE).sin() * 0.5)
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
        visualizer.update(Some((0..2048).map(|i| (i as f32 * 0.1).sin()).collect()));
        assert!(!visualizer.is_still());
        for _ in 0..60 {
            visualizer.update(None);
        }
        assert!(visualizer.is_still());
    }
}
