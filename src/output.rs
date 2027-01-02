//! Sends samples to the speakers. The audio callback never locks, allocates or waits.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, ErrorKind, StreamConfig};
use rtrb::{Consumer, Producer, RingBuffer};

use crate::equalizer::{Filters, Tone};

/// Audio decoded ahead of the speakers.
const BUFFER_SECONDS: usize = 1;

/// Length of the fade that hides clicks on pause, seek and volume changes.
const FADE_SECONDS: f32 = 0.005;

/// The last few milliseconds that were played, for drawing. Readers may see a mix of old and
/// new samples, which doesn't matter for a visualizer.
pub struct Tap {
    samples: [AtomicU32; Tap::LEN],
    at: AtomicUsize,
}

impl Default for Tap {
    fn default() -> Self {
        Self {
            samples: std::array::from_fn(|_| AtomicU32::new(0)),
            at: AtomicUsize::new(0),
        }
    }
}

impl Tap {
    pub const LEN: usize = 2048;

    fn push(&self, sample: f32) {
        let at = self.at.load(Ordering::Relaxed);
        self.samples[at % Self::LEN].store(sample.to_bits(), Ordering::Relaxed);
        self.at.store(at.wrapping_add(1), Ordering::Relaxed);
    }

    /// Copies the samples, oldest first.
    pub fn read(&self) -> Vec<f32> {
        let at = self.at.load(Ordering::Relaxed);
        (0..Self::LEN)
            .map(|i| self.samples[at.wrapping_add(i) % Self::LEN].load(Ordering::Relaxed))
            .map(f32::from_bits)
            .collect()
    }
}

pub struct Output {
    stream: cpal::Stream,
    samples: Producer<f32>,
    shared: Arc<Shared>,
    rate: u32,
    written: u64,
}

struct Shared {
    /// Frames taken out of the buffer so far, including flushed ones.
    consumed: AtomicU64,
    /// Volume as the bits of an f32.
    volume: AtomicU32,
    playing: AtomicBool,
    flush: AtomicBool,
}

impl Output {
    /// Opens the default device. Windows converts from `rate` and stereo to what it needs.
    /// `on_lost` runs when the device goes away or the default device changes.
    pub fn open(
        rate: u32,
        volume: f32,
        tap: Arc<Tap>,
        tone: Arc<Tone>,
        on_lost: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let device = cpal::default_host()
            .default_output_device()
            .context("no speakers or headphones found")?;
        let config = StreamConfig {
            channels: 2,
            sample_rate: rate,
            buffer_size: BufferSize::Default,
        };
        let (samples, consumer) = RingBuffer::new(rate as usize * 2 * BUFFER_SECONDS);
        let shared = Arc::new(Shared {
            consumed: AtomicU64::new(0),
            volume: AtomicU32::new(volume.to_bits()),
            playing: AtomicBool::new(true),
            flush: AtomicBool::new(false),
        });
        let mut renderer = Renderer {
            samples: consumer,
            shared: shared.clone(),
            tap,
            tone,
            filters: Filters::new(rate),
            gain: 0.0,
            step: 1.0 / (rate as f32 * FADE_SECONDS),
        };
        let stream = device
            .build_output_stream(
                config,
                move |out: &mut [f32], _: &cpal::OutputCallbackInfo| renderer.render(out),
                move |error| match error.kind() {
                    ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged => {}
                    _ => on_lost(),
                },
                None,
            )
            .context("could not open the audio device")?;
        stream.play().context("could not start the audio device")?;
        Ok(Self {
            stream,
            samples,
            shared,
            rate,
            written: 0,
        })
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Queues as many samples as fit and returns how many that was.
    pub fn write(&mut self, samples: &[f32]) -> usize {
        let fits = samples.len().min(self.samples.slots()) & !1;
        let (pushed, _) = self.samples.push_partial_slice(&samples[..fits]);
        self.written += pushed.len() as u64 / 2;
        pushed.len()
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn consumed(&self) -> u64 {
        self.shared.consumed.load(Ordering::Acquire)
    }

    pub fn set_volume(&self, volume: f32) {
        self.shared
            .volume
            .store(volume.to_bits(), Ordering::Relaxed);
    }

    /// Fades out and stops the device, so nothing runs while paused.
    pub fn pause(&self) -> Result<()> {
        self.shared.playing.store(false, Ordering::Release);
        std::thread::sleep(Duration::from_millis(30));
        Ok(self.stream.pause()?)
    }

    pub fn resume(&self) -> Result<()> {
        self.shared.playing.store(true, Ordering::Release);
        Ok(self.stream.play()?)
    }

    /// Throws away everything queued. Returns false if the device has stopped responding.
    pub fn flush(&self) -> bool {
        self.shared.flush.store(true, Ordering::Release);
        let _ = self.stream.play();
        let deadline = Instant::now() + Duration::from_millis(300);
        while self.shared.flush.load(Ordering::Acquire) {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        if !self.shared.playing.load(Ordering::Acquire) {
            let _ = self.stream.pause();
        }
        true
    }
}

struct Renderer {
    samples: Consumer<f32>,
    shared: Arc<Shared>,
    tap: Arc<Tap>,
    tone: Arc<Tone>,
    filters: Filters,
    gain: f32,
    step: f32,
}

impl Renderer {
    fn render(&mut self, out: &mut [f32]) {
        let flushing = self.shared.flush.load(Ordering::Acquire);
        let silent = flushing || !self.shared.playing.load(Ordering::Acquire);
        let target = if silent {
            0.0
        } else {
            f32::from_bits(self.shared.volume.load(Ordering::Relaxed))
        };

        let mut available = self.samples.slots() / 2;
        let mut consumed = 0;
        for frame in out.chunks_exact_mut(2) {
            self.gain += (target - self.gain).clamp(-self.step, self.step);
            // Once faded out, a paused stream keeps its place in the buffer.
            if available == 0 || (silent && self.gain == 0.0) {
                frame.fill(0.0);
                continue;
            }
            let next = [(); 2].map(|()| self.samples.pop().unwrap_or(0.0));
            // Here rather than earlier, so moving a slider is heard at once.
            let [left, right] = self.filters.run(&self.tone, next);
            // Taken before the volume, so quiet listening still looks lively.
            self.tap.push((left + right) / 2.0);
            frame[0] = left * self.gain;
            frame[1] = right * self.gain;
            available -= 1;
            consumed += 1;
        }

        if flushing {
            let rest = self.samples.slots();
            if let Ok(chunk) = self.samples.read_chunk(rest) {
                chunk.commit_all();
                consumed += rest as u64 / 2;
            }
            self.gain = 0.0;
            self.filters.reset();
        }
        self.shared.consumed.fetch_add(consumed, Ordering::Release);
        if flushing {
            self.shared.flush.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renderer(step: f32) -> (Producer<f32>, Renderer) {
        let (producer, samples) = RingBuffer::new(1000);
        let shared = Arc::new(Shared {
            consumed: AtomicU64::new(0),
            volume: AtomicU32::new(0.5f32.to_bits()),
            playing: AtomicBool::new(true),
            flush: AtomicBool::new(false),
        });
        let renderer = Renderer {
            samples,
            shared,
            tap: Arc::default(),
            tone: Arc::default(),
            filters: Filters::new(8000),
            gain: 0.0,
            step,
        };
        (producer, renderer)
    }

    #[test]
    fn fades_pauses_and_flushes() {
        let (mut producer, mut renderer) = renderer(0.25);
        producer.push_entire_slice(&[1.0; 100]).unwrap();
        let mut out = [9.0; 8];
        let mut render = |renderer: &mut Renderer| {
            renderer.render(&mut out);
            let left: Vec<f32> = out.iter().step_by(2).copied().collect();
            (left, renderer.shared.consumed.load(Ordering::Relaxed))
        };

        assert_eq!(render(&mut renderer), (vec![0.25, 0.5, 0.5, 0.5], 4));

        renderer.shared.playing.store(false, Ordering::Relaxed);
        assert_eq!(render(&mut renderer), (vec![0.25, 0.0, 0.0, 0.0], 5));
        assert_eq!(render(&mut renderer), (vec![0.0; 4], 5));

        renderer.shared.playing.store(true, Ordering::Relaxed);
        renderer.shared.flush.store(true, Ordering::Relaxed);
        assert_eq!(render(&mut renderer), (vec![0.0; 4], 50));
        assert!(!renderer.shared.flush.load(Ordering::Relaxed));

        // Running dry gives silence and doesn't move the position.
        assert_eq!(render(&mut renderer), (vec![0.0; 4], 50));
    }
}
