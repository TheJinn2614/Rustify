//! Turns singing into how likely each piece of a word is at every moment. The listening is done
//! by a small speech model from NVIDIA and Suno, run by Microsoft's ONNX Runtime. Both are only
//! fetched once the user wants lyrics synced, and only loaded while they are needed.

use std::f64::consts::PI;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::path::Path;
use std::ptr::{null, null_mut};

use anyhow::{bail, ensure, Context, Result};
use libloading::Library;

/// What the model listens to.
pub const RATE: u32 = 16_000;
/// Seconds between two of its answers.
pub const STEP: f64 = 0.08;
/// Slices of sound in a second, and how many make one answer.
const SLICES: usize = 100;
const JOINED: usize = 8;
/// Seconds listened to at once, and what is heard before and after to understand them.
const WINDOW: usize = 32;
const AROUND: usize = 4;
const BANDS: usize = 80;
const SIZE: usize = 512;
const HOP: usize = 160;

/// Answers for a whole song: for every step, the log of how likely each piece is.
pub struct Heard {
    pub scores: Vec<f32>,
    pub pieces: usize,
}

/// How loud each pitch is over time, the way the model was taught to hear.
struct Spectrum {
    window: Vec<f32>,
    /// For each band, where it begins and how much each frequency counts.
    bands: Vec<(usize, Vec<f32>)>,
    turns: Vec<(f32, f32)>,
}

impl Spectrum {
    fn new() -> Self {
        // A scale on which equal steps sound equally far apart.
        let to_scale = |hz: f64| match hz {
            hz if hz >= 1000.0 => 15.0 + (hz / 1000.0).ln() * 27.0 / 6.4f64.ln(),
            hz => hz * 3.0 / 200.0,
        };
        let to_hz = |mel: f64| match mel {
            mel if mel >= 15.0 => 1000.0 * ((mel - 15.0) * 6.4f64.ln() / 27.0).exp(),
            mel => mel * 200.0 / 3.0,
        };
        let top = to_scale(RATE as f64 / 2.0);
        let edges: Vec<f64> = (0..BANDS + 2)
            .map(|i| to_hz(top * i as f64 / (BANDS + 1) as f64))
            .collect();
        let bands = edges.windows(3).map(|edge| {
            let weight = |bin: usize| {
                let hz = bin as f64 * RATE as f64 / SIZE as f64;
                let up = (hz - edge[0]) / (edge[1] - edge[0]);
                let down = (edge[2] - hz) / (edge[2] - edge[1]);
                (up.min(down).max(0.0) * 2.0 / (edge[2] - edge[0])) as f32
            };
            let from = (0..=SIZE / 2).find(|&bin| weight(bin) > 0.0).unwrap_or(0);
            let weights = (from..=SIZE / 2).map(weight);
            (from, weights.take_while(|&weight| weight > 0.0).collect())
        });
        let turn = |i: usize| {
            let (sin, cos) = (-2.0 * PI * i as f64 / SIZE as f64).sin_cos();
            (cos as f32, sin as f32)
        };
        Self {
            window: (0..400)
                .map(|i| (0.5 - 0.5 * (2.0 * PI * i as f64 / 399.0).cos()) as f32)
                .collect(),
            bands: bands.collect(),
            turns: (0..SIZE / 2).map(turn).collect(),
        }
    }

    /// One row of bands for every slice.
    fn of(&self, sound: &[f32]) -> Vec<[f32; BANDS]> {
        let sharp = |i: isize| match i {
            0 => sound[0],
            i if i > 0 && (i as usize) < sound.len() => {
                sound[i as usize] - 0.97 * sound[i as usize - 1]
            }
            _ => 0.0,
        };
        let slices = sound.len() / HOP + 1;
        let mut wave = [(0.0f32, 0.0f32); SIZE];
        (0..slices)
            .map(|slice| {
                let start = (slice * HOP) as isize - self.window.len() as isize / 2;
                wave.fill((0.0, 0.0));
                for (i, weight) in self.window.iter().enumerate() {
                    wave[i].0 = sharp(start + i as isize) * weight;
                }
                self.split(&mut wave);
                let mut row = [0.0; BANDS];
                for (loud, (from, weights)) in row.iter_mut().zip(&self.bands) {
                    let bins = wave[*from..].iter().zip(weights);
                    let sum: f32 = bins.map(|((a, b), w)| (a * a + b * b) * w).sum();
                    *loud = (sum + 2f32.powi(-24)).ln();
                }
                row
            })
            .collect()
    }

    /// Splits a wave into its frequencies, in place.
    fn split(&self, wave: &mut [(f32, f32); SIZE]) {
        let bits = SIZE.trailing_zeros();
        for i in 0..SIZE {
            let j = i.reverse_bits() >> (usize::BITS - bits);
            if i < j {
                wave.swap(i, j);
            }
        }
        let mut half = 1;
        while half < SIZE {
            for start in (0..SIZE).step_by(half * 2) {
                for i in 0..half {
                    let (cos, sin) = self.turns[i * (SIZE / 2 / half)];
                    let (a, b) = (wave[start + i], wave[start + i + half]);
                    let b = (b.0 * cos - b.1 * sin, b.0 * sin + b.1 * cos);
                    wave[start + i] = (a.0 + b.0, a.1 + b.1);
                    wave[start + i + half] = (a.0 - b.0, a.1 - b.1);
                }
            }
            half *= 2;
        }
    }
}

/// Listens to a whole song in mono. `progress` runs from 0 to 1.
pub fn listen(folder: &Path, sound: &[f32], mut progress: impl FnMut(f32)) -> Result<Heard> {
    let model = Model::load(folder)?;
    let slices = Spectrum::new().of(sound);
    let (window, around) = (WINDOW * SLICES, AROUND * SLICES);
    let mut heard = Heard {
        scores: Vec::new(),
        pieces: 0,
    };
    for start in (0..slices.len()).step_by(window) {
        let from = start.saturating_sub(around);
        let part = &slices[from..(start + window + around).min(slices.len())];
        let (scores, pieces) = model.run(&evened(part), part.len())?;
        let skip = (start - from) / JOINED;
        let wanted = window.min(slices.len() - start).div_ceil(JOINED);
        let rows = scores.chunks_exact(pieces).skip(skip).take(wanted);
        heard.scores.extend(rows.flatten());
        heard.pieces = pieces;
        progress((start + window).min(slices.len()) as f32 / slices.len() as f32);
    }
    Ok(heard)
}

/// Gives every band the same average and spread, and puts the bands one after another.
fn evened(slices: &[[f32; BANDS]]) -> Vec<f32> {
    let count = slices.len() as f64;
    let mut all = Vec::with_capacity(slices.len() * BANDS);
    for band in 0..BANDS {
        let values = slices.iter().map(|slice| slice[band] as f64);
        let mean = values.clone().sum::<f64>() / count;
        let spread = values.clone().map(|v| (v - mean).powi(2)).sum::<f64>();
        let spread = (spread / (count - 1.0).max(1.0)).sqrt() + 1e-5;
        all.extend(values.map(|v| ((v - mean) / spread) as f32));
    }
    all
}

// The few parts of ONNX Runtime's C interface that are needed. It is one long list of functions
// whose order never changes, so each is known by its place in it.
type Status = *mut c_void;
type Handle = *mut c_void;

const API_VERSION: u32 = 17;
const GET_ERROR: usize = 2;
const CREATE_ENV: usize = 3;
const CREATE_SESSION: usize = 7;
const RUN: usize = 9;
const CREATE_OPTIONS: usize = 10;
const NO_MEMORY_PATTERN: usize = 17;
const NO_MEMORY_ARENA: usize = 19;
const SET_THREADS: usize = 24;
const CREATE_TENSOR: usize = 49;
const TENSOR_DATA: usize = 51;
const DIMENSION_COUNT: usize = 61;
const DIMENSIONS: usize = 62;
const TENSOR_SHAPE: usize = 65;
const CPU_MEMORY: usize = 69;
const CONFIGURE: usize = 130;
const RELEASE_STATUS: usize = 93;
const RELEASE_VALUE: usize = 96;
const RELEASE_SHAPE: usize = 99;

const FLOATS: c_int = 1;
const LONGS: c_int = 7;

#[repr(C)]
struct ApiBase {
    get_api: unsafe extern "system" fn(u32) -> *const *const c_void,
    version: unsafe extern "system" fn() -> *const c_char,
}

/// Lives as long as the process, which ends right after its one song. So nothing but what
/// piles up is ever released.
struct Model {
    _library: Library,
    api: *const *const c_void,
    session: Handle,
    memory: Handle,
}

/// Looks up a function and calls it.
macro_rules! call {
    ($api:expr, $place:expr, ($($kind:ty),*) -> $result:ty, $($value:expr),*) => {{
        let function = *$api.add($place);
        let function: unsafe extern "system" fn($($kind),*) -> $result = std::mem::transmute(function);
        function($($value),*)
    }};
}

impl Model {
    fn load(folder: &Path) -> Result<Self> {
        let library = folder.join(LIBRARY);
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get() / 2);
        unsafe {
            let library = Library::new(&library).context("could not load ONNX Runtime")?;
            let base: libloading::Symbol<unsafe extern "system" fn() -> *const ApiBase> =
                library.get(b"OrtGetApiBase\0")?;
            let api = ((*base()).get_api)(API_VERSION);
            ensure!(!api.is_null(), "this ONNX Runtime is too old");

            let (mut env, mut options) = (null_mut(), null_mut());
            let (mut session, mut memory) = (null_mut(), null_mut());
            let name = c"rustify".as_ptr();
            // Only errors are worth a message.
            let status = call!(api, CREATE_ENV, (c_int, *const c_char, *mut Handle) -> Status,
                3, name, &mut env);
            check(api, status)?;
            let status = call!(api, CREATE_OPTIONS, (*mut Handle) -> Status, &mut options);
            check(api, status)?;
            // Gives memory back in between instead of keeping the most it ever needed.
            for place in [NO_MEMORY_PATTERN, NO_MEMORY_ARENA] {
                check(api, call!(api, place, (Handle) -> Status, options))?;
            }
            let threads = threads.clamp(1, 6) as c_int;
            let status = call!(api, SET_THREADS, (Handle, c_int) -> Status, options, threads);
            check(api, status)?;
            // Threads with nothing to do sleep instead of going round in circles.
            let (spinning, no) = (c"session.intra_op.allow_spinning", c"0");
            let status = call!(api, CONFIGURE, (Handle, *const c_char, *const c_char) -> Status,
                options, spinning.as_ptr(), no.as_ptr());
            check(api, status)?;
            let path = native(&folder.join(MODEL))?;
            let status = call!(api, CREATE_SESSION,
                (Handle, *const c_void, Handle, *mut Handle) -> Status,
                env, path.as_ptr().cast(), options, &mut session);
            check(api, status).context("could not open the speech model")?;
            let status = call!(api, CPU_MEMORY, (c_int, c_int, *mut Handle) -> Status,
                1, 0, &mut memory);
            check(api, status)?;
            Ok(Self {
                _library: library,
                api,
                session,
                memory,
            })
        }
    }

    /// Returns a row of scores for every step, and how long a row is.
    fn run(&self, bands: &[f32], slices: usize) -> Result<(Vec<f32>, usize)> {
        let api = self.api;
        let length = [slices as i64];
        let (shape, one) = ([1, BANDS as i64, slices as i64], [1i64]);
        unsafe {
            let tensor = |data: *const c_void, bytes: usize, shape: &[i64], kind: c_int| {
                let mut value: Handle = null_mut();
                let status = call!(api, CREATE_TENSOR,
                    (Handle, *const c_void, usize, *const i64, usize, c_int, *mut Handle) -> Status,
                    self.memory, data, bytes, shape.as_ptr(), shape.len(), kind, &mut value);
                check(api, status).map(|()| value)
            };
            let bytes = std::mem::size_of_val(bands);
            let sound = tensor(bands.as_ptr().cast(), bytes, &shape, FLOATS)?;
            let length = tensor(length.as_ptr().cast(), 8, &one, LONGS)?;
            let inputs = [c"audio_signal".as_ptr(), c"length".as_ptr()];
            let outputs = [c"logprobs".as_ptr()];
            let values = [sound, length];
            let mut answer: Handle = null_mut();
            let status = call!(api, RUN,
                (Handle, *const c_void, *const *const c_char, *const Handle, usize,
                 *const *const c_char, usize, *mut Handle) -> Status,
                self.session, null(), inputs.as_ptr(), values.as_ptr(), 2,
                outputs.as_ptr(), 1, &mut answer);
            check(api, status)?;

            let mut shape: Handle = null_mut();
            check(
                api,
                call!(api, TENSOR_SHAPE, (Handle, *mut Handle) -> Status,
                answer, &mut shape),
            )?;
            let (mut count, mut sizes) = (0usize, [0i64; 3]);
            check(
                api,
                call!(api, DIMENSION_COUNT, (Handle, *mut usize) -> Status,
                shape, &mut count),
            )?;
            ensure!(count == 3, "the speech model answered oddly");
            check(
                api,
                call!(api, DIMENSIONS, (Handle, *mut i64, usize) -> Status,
                shape, sizes.as_mut_ptr(), 3),
            )?;
            let mut data: *mut f32 = null_mut();
            check(
                api,
                call!(api, TENSOR_DATA, (Handle, *mut *mut f32) -> Status,
                answer, &mut data),
            )?;
            let (rows, pieces) = (sizes[1] as usize, sizes[2] as usize);
            let scores = std::slice::from_raw_parts(data, rows * pieces).to_vec();
            call!(api, RELEASE_SHAPE, (Handle) -> (), shape);
            for value in [sound, length, answer] {
                call!(api, RELEASE_VALUE, (Handle) -> (), value);
            }
            Ok((scores, pieces))
        }
    }
}

unsafe fn check(api: *const *const c_void, status: Status) -> Result<()> {
    if status.is_null() {
        return Ok(());
    }
    let text = call!(api, GET_ERROR, (Status) -> *const c_char, status);
    let text = CStr::from_ptr(text).to_string_lossy().into_owned();
    call!(api, RELEASE_STATUS, (Status) -> (), status);
    bail!("{text}")
}

pub const MODEL: &str = "model.int8.onnx";
pub const LIBRARY: &str = if cfg!(windows) {
    "onnxruntime.dll"
} else {
    "libonnxruntime.so"
};

/// A path the way the system writes it, with a zero at the end.
#[cfg(windows)]
fn native(path: &Path) -> Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    Ok(path.as_os_str().encode_wide().chain([0]).collect())
}

#[cfg(not(windows))]
fn native(path: &Path) -> Result<Vec<u8>> {
    let path = std::ffi::CString::new(path.to_str().context("odd folder name")?)?;
    Ok(path.into_bytes_with_nul())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_band_a_tone_is_in() {
        let tone = |hz: f64| -> Vec<f32> {
            let wave = |i| (2.0 * PI * hz * i as f64 / RATE as f64).sin() as f32;
            (0..RATE / 2).map(wave).collect()
        };
        let spectrum = Spectrum::new();
        let loudest = |hz| {
            let row = spectrum.of(&tone(hz))[25];
            (0..BANDS)
                .max_by(|&a, &b| row[a].total_cmp(&row[b]))
                .unwrap()
        };
        // Checked against the tools the model was made with.
        let places = [200.0, 1000.0, 4000.0].map(loudest);
        assert!(places[0] < places[1] && places[1] < places[2], "{places:?}");
        assert_eq!(spectrum.of(&tone(440.0)).len(), 51);
    }

    #[test]
    fn evens_out_the_bands() {
        let slices: Vec<[f32; BANDS]> = (0..10).map(|i| [i as f32 * 3.0 + 7.0; BANDS]).collect();
        let even = evened(&slices);
        let first = &even[..10];
        assert!(first.iter().sum::<f32>().abs() < 1e-4);
        assert!((first[9] - 1.4863).abs() < 1e-3);
    }
}
