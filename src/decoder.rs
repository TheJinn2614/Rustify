//! Turns an audio file into interleaved stereo samples.

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::units::{Time, TimeBase};

/// Damaged packets tolerated in a row before a file is given up on.
const MAX_BAD_PACKETS: usize = 200;

/// Symphonia's own decoders, and one for Opus, which it doesn't have yet.
static CODECS: LazyLock<CodecRegistry> = LazyLock::new(|| {
    let mut codecs = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut codecs);
    codecs.register_audio_decoder::<symphonia_opus::OpusDecoder>();
    codecs
});

pub struct Decoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    rate: u32,
    /// The first decoded packet, read early because only it tells the true sample rate.
    first: Vec<f32>,
    /// Frames still to drop after a seek landed slightly early.
    skip: usize,
    scratch: Vec<f32>,
}

impl Decoder {
    pub fn open(source: Box<dyn MediaSource>) -> Result<Self> {
        let stream = MediaSourceStream::new(source, Default::default());
        let format = symphonia::default::get_probe()
            .probe(
                &Default::default(),
                stream,
                Default::default(),
                Default::default(),
            )
            .context("not a supported audio file")?;
        let track = format
            .default_track(TrackType::Audio)
            .context("no audio in this file")?;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .context("unknown audio codec")?;
        let decoder = CODECS.make_audio_decoder(params, &AudioDecoderOptions::default())?;

        let mut opened = Self {
            track_id: track.id,
            time_base: track.time_base,
            format,
            decoder,
            rate: 0,
            first: Vec::new(),
            skip: 0,
            scratch: Vec::new(),
        };
        let mut first = Vec::new();
        if !opened.read(&mut first)? {
            bail!("no audio in this file");
        }
        opened.first = first;
        Ok(opened)
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Replaces `out` with the next stretch of audio. Returns false at the end of the track.
    pub fn read(&mut self, out: &mut Vec<f32>) -> Result<bool> {
        out.clear();
        if !self.first.is_empty() {
            std::mem::swap(out, &mut self.first);
            self.first = Vec::new();
            return Ok(true);
        }

        let mut bad_packets = 0;
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) | Err(Error::ResetRequired) => return Ok(false),
                // How a file that was cut short ends.
                Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(false)
                }
                Err(e) => return Err(e.into()),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let audio = match self.decoder.decode(&packet) {
                Ok(audio) => audio,
                Err(Error::DecodeError(_) | Error::IoError(_)) if bad_packets < MAX_BAD_PACKETS => {
                    bad_packets += 1;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };

            let rate = audio.spec().rate();
            let channels = audio.num_planes();
            if self.rate == 0 {
                self.rate = rate;
            }
            audio.copy_to_vec_interleaved(&mut self.scratch);
            to_stereo(&self.scratch, channels, out);

            let skip = self.skip.min(out.len() / 2);
            out.drain(..skip * 2);
            self.skip -= skip;
            if !out.is_empty() {
                return Ok(true);
            }
        }
    }

    pub fn seek(&mut self, to: Duration) -> Result<()> {
        self.first = Vec::new();
        let seeked = self.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::from_nanos_u64(to.as_nanos() as u64),
                track_id: Some(self.track_id),
            },
        )?;
        self.decoder.reset();
        let early = seeked
            .required_ts
            .saturating_delta(seeked.actual_ts)
            .get()
            .max(0);
        self.skip = match self.time_base {
            Some(base) => {
                let seconds = early as f64 * base.numer.get() as f64 / base.denom.get() as f64;
                (seconds * self.rate as f64).round() as usize
            }
            None => 0,
        };
        Ok(())
    }
}

/// Appends `samples` to `out` as stereo. Mono is doubled, and surround keeps its front pair.
fn to_stereo(samples: &[f32], channels: usize, out: &mut Vec<f32>) {
    match channels {
        0 => {}
        1 => out.extend(samples.iter().flat_map(|&s| [s, s])),
        2 => out.extend_from_slice(samples),
        _ => out.extend(samples.chunks_exact(channels).flat_map(|f| [f[0], f[1]])),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Cursor;

    /// A mono 16-bit WAV whose samples count upwards, so positions can be checked.
    pub fn counting_wav(rate: u32, frames: u32) -> Vec<u8> {
        let data = frames * 2;
        let mut out = Vec::new();
        out.extend(b"RIFF");
        out.extend((36 + data).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend(16u32.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(rate.to_le_bytes());
        out.extend((rate * 2).to_le_bytes());
        out.extend(2u16.to_le_bytes());
        out.extend(16u16.to_le_bytes());
        out.extend(b"data");
        out.extend(data.to_le_bytes());
        for i in 0..frames {
            out.extend(((i % 30000) as i16).to_le_bytes());
        }
        out
    }

    fn read_all(decoder: &mut Decoder) -> Vec<f32> {
        let (mut all, mut block) = (Vec::new(), Vec::new());
        while decoder.read(&mut block).unwrap() {
            all.extend_from_slice(&block);
        }
        all
    }

    #[test]
    fn reads_every_frame_and_seeks_exactly() {
        let wav = counting_wav(8000, 20000);
        let mut decoder = Decoder::open(Box::new(Cursor::new(wav))).unwrap();
        assert_eq!(decoder.rate(), 8000);
        assert_eq!(read_all(&mut decoder).len(), 20000 * 2);

        decoder.seek(Duration::from_millis(1500)).unwrap();
        let rest = read_all(&mut decoder);
        assert_eq!(rest.len(), 8000 * 2);
        assert_eq!((rest[0] * 32768.0).round(), 12000.0);
    }

    #[test]
    fn rejects_garbage() {
        assert!(Decoder::open(Box::new(Cursor::new(vec![7u8; 5000]))).is_err());
        assert!(Decoder::open(Box::new(Cursor::new(Vec::new()))).is_err());
    }
}
