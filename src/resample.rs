//! Changes the sample rate of a song, which is only needed to blend two songs whose rates differ.
//! Otherwise every song plays at its own.

use std::f64::consts::PI;

/// Input frames on either side of each output frame that are taken into account.
const REACH: usize = 32;

pub struct Resampler {
    /// Output and input frames in the smallest stretch that has a whole number of both.
    up: usize,
    down: usize,
    half: usize,
    /// For each position between two input frames, how much every frame around it counts.
    weights: Vec<f32>,
    /// Input that is still needed, interleaved.
    held: Vec<f32>,
    /// Where the next output frame lies: a whole frame of `held` and a part of `up`.
    at: usize,
    part: usize,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        let common = gcd(from, to);
        let (up, down) = ((to / common) as usize, (from / common) as usize);
        // Going down, whatever is too high for the new rate has to go.
        let cut = (to as f64 / from as f64).min(1.0) * 0.95;
        let half = (REACH as f64 / cut).ceil() as usize;
        let mut weights = Vec::with_capacity(up * half * 2);
        for part in 0..up {
            let offset = part as f64 / up as f64;
            let row: Vec<f64> = (0..half * 2)
                .map(|i| {
                    let away = i as f64 - (half as f64 - 1.0) - offset;
                    sinc(away * cut) * cut * kaiser(away / half as f64)
                })
                .collect();
            // So the level doesn't depend on the position.
            let sum: f64 = row.iter().sum();
            weights.extend(row.iter().map(|weight| (weight / sum) as f32));
        }
        Self {
            up,
            down,
            half,
            weights,
            // Silence before the start, so the first frame has something around it.
            held: vec![0.0; (half - 1) * 2],
            at: 0,
            part: 0,
        }
    }

    pub fn reset(&mut self) {
        self.held.clear();
        self.held.resize((self.half - 1) * 2, 0.0);
        (self.at, self.part) = (0, 0);
    }

    /// Takes in samples and appends what comes of them.
    pub fn run(&mut self, samples: &[f32], out: &mut Vec<f32>) {
        self.held.extend_from_slice(samples);
        let width = self.half * 2;
        while (self.at + width) * 2 <= self.held.len() {
            let weights = &self.weights[self.part * width..][..width];
            let frames = &self.held[self.at * 2..][..width * 2];
            let (mut left, mut right) = (0.0, 0.0);
            for (frame, weight) in frames.chunks_exact(2).zip(weights) {
                left += frame[0] * weight;
                right += frame[1] * weight;
            }
            out.extend([left, right]);
            self.part += self.down;
            self.at += self.part / self.up;
            self.part %= self.up;
        }
        let gone = self.at.min(self.held.len() / 2);
        self.held.drain(..gone * 2);
        self.at -= gone;
    }

    /// The last bit, once there is no more input.
    pub fn finish(&mut self, out: &mut Vec<f32>) {
        self.run(&vec![0.0; self.half * 2], out);
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-9 {
        1.0
    } else {
        (PI * x).sin() / (PI * x)
    }
}

/// Fades the sinc out towards its ends, which keeps what is left of wrong frequencies about
/// 100 dB down.
fn kaiser(x: f64) -> f64 {
    const SHAPE: f64 = 10.0;
    let bessel = |x: f64| {
        let (mut sum, mut term) = (1.0, 1.0);
        for k in 1..40 {
            term *= (x / 2.0 / k as f64).powi(2);
            sum += term;
        }
        sum
    };
    if x.abs() >= 1.0 {
        0.0
    } else {
        bessel(SHAPE * (1.0 - x * x).sqrt()) / bessel(SHAPE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, frequency: f64, frames: usize) -> Vec<f32> {
        let wave = (0..frames).map(|i| (2.0 * PI * frequency * i as f64 / rate as f64).sin());
        wave.flat_map(|s| [s as f32, -s as f32]).collect()
    }

    #[test]
    fn keeps_a_tone_in_place_and_clean() {
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (22_050, 48_000),
            (96_000, 44_100),
        ] {
            let mut resampler = Resampler::new(from, to);
            let input = tone(from, 1000.0, from as usize / 2);
            let mut out = Vec::new();
            // In odd pieces, as decoders give them.
            input.chunks(1154).for_each(|c| resampler.run(c, &mut out));
            resampler.finish(&mut out);
            let wanted = tone(to, 1000.0, to as usize / 2);
            assert!(
                out.len().abs_diff(wanted.len()) < 200,
                "{} {}",
                out.len(),
                wanted.len()
            );
            // Apart from the edges, where the tone starts out of nothing.
            let middle = 1000..wanted.len() - 1000;
            let off = middle
                .map(|i| (out[i] - wanted[i]).abs())
                .fold(0.0, f32::max);
            assert!(off < 2e-4, "{from} to {to}: {off}");
        }
    }

    #[test]
    fn leaves_out_what_the_new_rate_cannot_hold() {
        let mut resampler = Resampler::new(48_000, 22_050);
        let mut out = Vec::new();
        resampler.run(&tone(48_000, 15_000.0, 20_000), &mut out);
        let rest = out[1000..].iter().fold(0.0f32, |most, s| most.max(s.abs()));
        assert!(rest < 1e-3, "{rest}");
    }
}
