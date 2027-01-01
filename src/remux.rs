//! Moves downloaded audio into files that can hold tags and a length, without re-encoding it.
//!
//! YouTube sends Opus in WebM and SoundCloud sends AAC in fragmented MP4. Players and tag editors
//! want Ogg Opus and ordinary M4A.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_OPUS};
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;

/// Rewrites the file next to itself if it needs it. Returns the one to keep.
pub fn tidy(path: &Path) -> Result<PathBuf> {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let extension = extension.to_ascii_lowercase();
    if matches!(extension.as_str(), "mp3" | "flac" | "wav" | "ogg" | "opus") {
        return Ok(path.into());
    }

    let stream = MediaSourceStream::new(Box::new(File::open(path)?), Default::default());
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
    let params = track.codec_params.as_ref().and_then(|p| p.audio());
    let params = params.context("unknown audio codec")?;
    let id = track.id;
    let setup = params.extra_data.as_deref().unwrap_or_default().to_vec();
    let channels = params.channels.as_ref().map_or(2, |c| c.count());
    let scale = track.time_base.map_or(0, |base| base.denom.get());
    let codec = params.codec;

    let name = path.file_stem().unwrap_or_default();
    let target = |extension| {
        let name = format!("{}-tidy", name.to_string_lossy());
        path.with_file_name(name).with_extension(extension)
    };
    if codec == CODEC_ID_OPUS {
        let target = target("opus");
        let mut ogg = Ogg::new(BufWriter::new(File::create(&target)?));
        ogg.headers(&setup, channels as u8)?;
        for_each_packet(format, id, |data, _| ogg.packet(data))?;
        ogg.finish()?;
        Ok(target)
    } else if codec == CODEC_ID_AAC && extension != "aac" {
        ensure!(!setup.is_empty() && scale > 0, "damaged audio file");
        let target = target("m4a");
        let mut m4a = M4a::new(BufWriter::new(File::create(&target)?), channels, scale)?;
        for_each_packet(format, id, |data, length| m4a.packet(data, length as u32))?;
        m4a.finish(&setup)?;
        Ok(target)
    } else if matches!(extension.as_str(), "m4a" | "aac") {
        Ok(path.into())
    } else {
        bail!("unsupported kind of audio")
    }
}

fn for_each_packet(
    mut format: Box<dyn FormatReader + '_>,
    track: u32,
    mut action: impl FnMut(&[u8], u64) -> Result<()>,
) -> Result<()> {
    let mut any = false;
    loop {
        match format.next_packet() {
            Ok(Some(packet)) if packet.track_id == track => {
                action(&packet.data, packet.dur.get())?;
                any = true;
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error.into()),
        }
    }
    ensure!(any, "no audio in this file");
    Ok(())
}

/// Writes one Ogg Opus stream (RFC 7845).
struct Ogg<W: Write> {
    out: W,
    page: u32,
    /// Samples up to the end of the last packet, at 48 kHz.
    position: u64,
    lacing: Vec<u8>,
    body: Vec<u8>,
    samples_in_page: u64,
}

impl<W: Write> Ogg<W> {
    fn new(out: W) -> Self {
        Self {
            out,
            page: 0,
            position: 0,
            lacing: Vec::new(),
            body: Vec::new(),
            samples_in_page: 0,
        }
    }

    fn headers(&mut self, head: &[u8], channels: u8) -> Result<()> {
        let head = if head.starts_with(b"OpusHead") {
            head.to_vec()
        } else {
            let mut head = b"OpusHead\x01".to_vec();
            head.push(channels);
            head.extend(312u16.to_le_bytes());
            head.extend(48000u32.to_le_bytes());
            head.extend([0, 0, 0]);
            head
        };
        self.add(&head);
        self.flush(0x02)?;

        let vendor = b"Rustify";
        let mut tags = b"OpusTags".to_vec();
        tags.extend((vendor.len() as u32).to_le_bytes());
        tags.extend(vendor);
        tags.extend(0u32.to_le_bytes());
        self.add(&tags);
        self.flush(0)
    }

    fn packet(&mut self, data: &[u8]) -> Result<()> {
        // A page holds 255 pieces at most, and about a second makes seeking quick.
        let pieces = data.len() / 255 + 1;
        ensure!(pieces <= 255, "damaged audio file");
        if self.lacing.len() + pieces > 255 || self.samples_in_page >= 48_000 {
            self.flush(0)?;
        }
        let samples = opus_samples(data);
        self.add(data);
        self.position += samples;
        self.samples_in_page += samples;
        Ok(())
    }

    fn add(&mut self, data: &[u8]) {
        self.lacing.extend(vec![255; data.len() / 255]);
        self.lacing.push((data.len() % 255) as u8);
        self.body.extend_from_slice(data);
    }

    fn flush(&mut self, flags: u8) -> Result<()> {
        let mut page = b"OggS\0".to_vec();
        page.push(flags);
        page.extend(self.position.to_le_bytes());
        page.extend(0x5275_7374u32.to_le_bytes());
        page.extend(self.page.to_le_bytes());
        page.extend([0; 4]);
        page.push(self.lacing.len() as u8);
        page.append(&mut self.lacing);
        page.append(&mut self.body);
        let sum = ogg_checksum(&page);
        page[22..26].copy_from_slice(&sum.to_le_bytes());
        self.out.write_all(&page)?;
        self.page += 1;
        self.samples_in_page = 0;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.flush(0x04)?;
        Ok(self.out.flush()?)
    }
}

/// How many samples a packet lasts at 48 kHz, from its first bytes (RFC 6716, section 3.1).
fn opus_samples(packet: &[u8]) -> u64 {
    let Some(&first) = packet.first() else {
        return 0;
    };
    let kind = first >> 3;
    let frame = match kind {
        0..=11 => [480, 960, 1920, 2880][(kind % 4) as usize],
        12..=15 => [480, 960][(kind % 2) as usize],
        _ => [120, 240, 480, 960][(kind % 4) as usize],
    };
    let frames = match first & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => packet.get(1).map_or(0, |count| (count & 0x3f) as u64),
    };
    frame * frames
}

fn ogg_checksum(page: &[u8]) -> u32 {
    page.iter().fold(0, |sum, &byte| {
        (0..8).fold(sum ^ ((byte as u32) << 24), |sum, _| {
            (sum << 1) ^ if sum >> 31 == 1 { 0x04c1_1db7 } else { 0 }
        })
    })
}

/// Samples kept together in an M4A.
const CHUNK: usize = 50;

/// Writes an M4A with one AAC track, the index last.
struct M4a<W: Write + Seek> {
    out: W,
    channels: u16,
    /// Ticks in a second.
    scale: u32,
    at: u64,
    sizes: Vec<u32>,
    chunks: Vec<u32>,
    /// Runs of packets that last equally long.
    lengths: Vec<(u32, u32)>,
}

/// Where the audio starts: after the file type box and the audio box's own header.
const AUDIO_START: u64 = 28 + 8;

impl<W: Write + Seek> M4a<W> {
    fn new(mut out: W, channels: usize, scale: u32) -> Result<Self> {
        let kind = boxed(b"ftyp", &[b"M4A \0\0\0\0M4A mp42isom".as_slice()]);
        out.write_all(&kind)?;
        out.write_all(&[0, 0, 0, 0, b'm', b'd', b'a', b't'])?;
        Ok(Self {
            out,
            channels: channels as u16,
            scale,
            at: AUDIO_START,
            sizes: Vec::new(),
            chunks: Vec::new(),
            lengths: Vec::new(),
        })
    }

    fn packet(&mut self, data: &[u8], length: u32) -> Result<()> {
        if self.sizes.len() % CHUNK == 0 {
            self.chunks.push(u32::try_from(self.at)?);
        }
        self.sizes.push(data.len() as u32);
        match self.lengths.last_mut() {
            Some((count, last)) if *last == length => *count += 1,
            _ => self.lengths.push((1, length)),
        }
        self.at += data.len() as u64;
        Ok(self.out.write_all(data)?)
    }

    fn finish(mut self, setup: &[u8]) -> Result<()> {
        let index = self.index(setup);
        self.out.write_all(&index)?;
        let size = u32::try_from(self.at - AUDIO_START + 8)?;
        self.out.seek(SeekFrom::Start(AUDIO_START - 8))?;
        self.out.write_all(&size.to_be_bytes())?;
        Ok(self.out.flush()?)
    }

    fn index(&self, setup: &[u8]) -> Vec<u8> {
        let ticks: u64 = self.lengths.iter().map(|&(n, l)| n as u64 * l as u64).sum();
        let ticks = ticks.min(u32::MAX as u64) as u32;
        let count = self.sizes.len() as u32;
        let matrix = numbers(&[0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000]);

        let bits: u64 = self.sizes.iter().map(|&size| size as u64 * 8).sum();
        let rate = (bits * self.scale as u64 / ticks.max(1) as u64) as u32;
        // The descriptor that carries the decoder's setup.
        let decoder = [
            &[0x40, 0x15, 0, 0, 0][..],
            &rate.to_be_bytes(),
            &rate.to_be_bytes(),
            &described(5, setup),
        ];
        let stream = [&[0, 0, 0][..], &described(4, &decoder.concat()), &[6, 1, 2]];
        let esds = boxed(b"esds", &[&[0; 4], &described(3, &stream.concat())]);
        let mp4a = boxed(
            b"mp4a",
            &[
                &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0],
                &self.channels.to_be_bytes(),
                &[0, 16, 0, 0, 0, 0],
                &((self.scale.min(0xffff)) << 16).to_be_bytes(),
                &esds,
            ],
        );

        let mut lengths = vec![self.lengths.len() as u32];
        lengths.extend(
            self.lengths
                .iter()
                .flat_map(|&(count, length)| [count, length]),
        );
        let full = count / CHUNK as u32;
        let rest = count % CHUNK as u32;
        let mut grouping = Vec::new();
        if full > 0 {
            grouping.extend([1, CHUNK as u32, 1]);
        }
        if rest > 0 {
            grouping.extend([full + 1, rest, 1]);
        }
        grouping.insert(0, grouping.len() as u32 / 3);
        let mut chunks = vec![self.chunks.len() as u32];
        chunks.extend(&self.chunks);
        let mut sizes = vec![0, count];
        sizes.extend(&self.sizes);

        let table = boxed(
            b"stbl",
            &[
                &boxed(b"stsd", &[&numbers(&[0, 1]), &mp4a]),
                &list(b"stts", &lengths),
                &list(b"stsc", &grouping),
                &list(b"stsz", &sizes),
                &list(b"stco", &chunks),
            ],
        );
        let source = boxed(b"url ", &[&[0, 0, 0, 1]]);
        let media = boxed(
            b"minf",
            &[
                &boxed(b"smhd", &[&[0; 8]]),
                &boxed(b"dinf", &[&boxed(b"dref", &[&numbers(&[0, 1]), &source])]),
                &table,
            ],
        );
        let handler = [&numbers(&[0, 0])[..], b"soun", &[0; 12], b"\0"];
        let media = boxed(
            b"mdia",
            &[
                &list(b"mdhd", &[0, 0, self.scale, ticks, 0x55c4_0000]),
                &boxed(b"hdlr", &handler),
                &media,
            ],
        );
        let track = [
            &numbers(&[7, 0, 0, 1, 0, ticks, 0, 0, 0, 0x0100_0000])[..],
            &matrix,
            &[0; 8],
        ];
        let movie = [
            &numbers(&[0, 0, 0, self.scale, ticks, 0x10000, 0x0100_0000, 0, 0])[..],
            &matrix,
            &[0; 24],
            &[0, 0, 0, 2],
        ];
        boxed(
            b"moov",
            &[
                &boxed(b"mvhd", &movie),
                &boxed(b"trak", &[&boxed(b"tkhd", &track), &media]),
            ],
        )
    }
}

fn numbers(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_be_bytes())
        .collect()
}

fn boxed(name: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let size: usize = parts.iter().map(|part| part.len()).sum();
    let mut out = ((size + 8) as u32).to_be_bytes().to_vec();
    out.extend(name);
    out.extend(parts.concat());
    out
}

/// A box of version 0 that is nothing but numbers.
fn list(name: &[u8; 4], values: &[u32]) -> Vec<u8> {
    boxed(name, &[&[0; 4], &numbers(values)])
}

fn described(tag: u8, content: &[u8]) -> Vec<u8> {
    let size = content.len() as u32;
    let mut out = vec![tag];
    out.extend([21, 14, 7].map(|shift| (size >> shift) as u8 | 0x80));
    out.push(size as u8 & 0x7f);
    out.extend(content);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_opus_packets() {
        // 20 ms of music, two such frames, and three counted ones.
        assert_eq!(opus_samples(&[0xfc]), 960);
        assert_eq!(opus_samples(&[0xfd]), 1920);
        assert_eq!(opus_samples(&[0xff, 3]), 2880);
        assert_eq!(opus_samples(&[]), 0);
    }

    #[test]
    fn packs_opus_that_reads_back() -> Result<()> {
        let mut file = Vec::new();
        let mut ogg = Ogg::new(&mut file);
        ogg.headers(&[], 2)?;
        // Silence, and lengths around the limits of a piece.
        let packets: Vec<Vec<u8>> = [1, 254, 255, 256, 700]
            .iter()
            .cycle()
            .take(400)
            .map(|&size| {
                let mut packet = vec![0u8; size];
                packet[0] = 0xfc;
                packet
            })
            .collect();
        for packet in &packets {
            ogg.packet(packet)?;
        }
        ogg.finish()?;

        let folder = tempfile::tempdir()?;
        let path = folder.path().join("a.opus");
        std::fs::write(&path, file)?;
        let stream = MediaSourceStream::new(Box::new(File::open(&path)?), Default::default());
        let format = symphonia::default::get_probe().probe(
            &Default::default(),
            stream,
            Default::default(),
            Default::default(),
        )?;
        let id = format.default_track(TrackType::Audio).unwrap().id;
        let mut back = Vec::new();
        for_each_packet(format, id, |data, _| {
            back.push(data.to_vec());
            Ok(())
        })?;
        assert_eq!(back, packets);
        let (meta, damage) = crate::tags::read(&path)?;
        assert!(damage.is_none());
        // 400 packets of 20 ms, less the start that decoders drop.
        assert_eq!(meta.duration_ms, Some(7994));
        Ok(())
    }
}
