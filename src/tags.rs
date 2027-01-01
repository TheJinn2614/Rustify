//! Reads tags and audio properties. Never writes to the file.

use std::fs::File;
use std::io::{BufReader, Seek};
use std::path::Path;

use anyhow::Result;
use lofty::config::ParseOptions;
use lofty::error::FileParseError;
use lofty::file::{AudioFile, FileType, TaggedFile, TaggedFileExt};
use lofty::mp4::{Mp4Codec, Mp4File};
use lofty::mpeg::{Layer, MpegFile};
use lofty::picture::PictureType;
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};

#[derive(Debug, Default, PartialEq)]
pub struct Metadata {
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub year: Option<u16>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub duration_ms: Option<i64>,
    pub bitrate_kbps: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u8>,
    /// The codec found inside the file, whatever its extension says.
    pub codec: String,
    /// True when the title came from a tag and not from the file name.
    pub tagged: bool,
}

/// Reads a file's metadata. A damaged file still gives a usable entry named after the file,
/// along with the parse error. `Err` means the file could not be opened at all.
pub fn read(path: &Path) -> Result<(Metadata, Option<FileParseError>)> {
    let file = File::open(path)?;
    let mut meta = Metadata {
        codec: "unknown".into(),
        ..Default::default()
    };
    let error = match parse(path, file) {
        Ok((tagged, codec)) => {
            fill(&mut meta, &tagged);
            meta.codec = codec;
            None
        }
        Err(error) => Some(error),
    };

    meta.tagged = !meta.title.is_empty();
    if !meta.tagged {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let (artist, title) = from_file_name(&stem);
        meta.title = title;
        meta.artist = meta.artist.or(artist);
    }
    Ok((meta, error))
}

/// The picture embedded in a file, still encoded. Prefers the front cover.
pub fn cover(path: &Path) -> Option<Vec<u8>> {
    let mut options = ParseOptions::new();
    options.read_properties(false);
    let file = Probe::open(path)
        .ok()?
        .guess_file_type()
        .ok()?
        .options(options)
        .read()
        .ok()?;
    let pictures = || file.tags().iter().flat_map(|tag| tag.pictures());
    let front = pictures().find(|picture| picture.pic_type() == PictureType::CoverFront);
    Some(front.or_else(|| pictures().next())?.data().to_vec())
}

/// Every set of lyrics inside a file, timed ones first and in the LRC format.
pub fn lyrics(path: &Path) -> Vec<String> {
    let mut options = ParseOptions::new();
    options.read_properties(false).read_cover_art(false);
    let file = Probe::open(path)
        .and_then(|probe| Ok(probe.guess_file_type()?))
        .and_then(|probe| probe.options(options).read());
    let Ok(file) = file else {
        return Vec::new();
    };
    let keys = [ItemKey::Lyrics, ItemKey::UnsyncLyrics];
    let mut found: Vec<String> = file
        .tags()
        .iter()
        .flat_map(|tag| keys.iter().flat_map(|key| tag.get_strings(*key)))
        .filter_map(clean)
        .collect();
    found.dedup();
    found.sort_by_key(|text| !text.contains("[00:"));
    found
}

fn parse(path: &Path, file: File) -> Result<(TaggedFile, String), FileParseError> {
    let mut options = ParseOptions::new();
    options.read_cover_art(false);

    // Start from the extension, then let the file's content overrule it.
    let mut probe = Probe::new(BufReader::new(file));
    if let Some(by_extension) = FileType::from_path(path) {
        probe = probe.set_file_type(by_extension);
    }
    let probe = probe.guess_file_type()?;
    let kind = probe.file_type();
    let mut reader = probe.into_inner();
    reader.rewind()?;

    Ok(match kind {
        Some(FileType::Mpeg) => {
            let file = MpegFile::read_from(&mut reader, options)?;
            let codec = match file.properties().layer() {
                Layer::Layer1 => "mp1",
                Layer::Layer2 => "mp2",
                Layer::Layer3 => "mp3",
            };
            (file.into(), codec.into())
        }
        Some(FileType::Mp4) => {
            let file = Mp4File::read_from(&mut reader, options)?;
            let codec = match file.properties().codec() {
                Some(Mp4Codec::ALAC) => "alac",
                Some(Mp4Codec::MP3) => "mp3",
                Some(Mp4Codec::FLAC) => "flac",
                _ => "aac",
            };
            (file.into(), codec.into())
        }
        Some(kind) => {
            let file = Probe::with_file_type(reader, kind)
                .options(options)
                .read()?;
            (file, format!("{kind:?}").to_lowercase())
        }
        None => return Err(lofty::error::UnknownFormatError.into()),
    })
}

fn fill(meta: &mut Metadata, file: &TaggedFile) {
    let properties = file.properties();
    meta.duration_ms = Some(properties.duration().as_millis() as i64).filter(|&ms| ms > 0);
    meta.bitrate_kbps = properties.audio_bitrate().filter(|&b| b > 0);
    meta.sample_rate = properties.sample_rate();
    meta.channels = properties.channels();

    // A file can carry several tags (ID3v2 and ID3v1, say). Take each field from the first
    // tag that has it, starting with the format's main one.
    let main = file.primary_tag();
    let others = file
        .tags()
        .iter()
        .filter(|tag| main.is_none_or(|main| main.tag_type() != tag.tag_type()));
    for tag in main.into_iter().chain(others) {
        if meta.title.is_empty() {
            meta.title = tag.title().and_then(|t| clean(&t)).unwrap_or_default();
        }
        meta.artist = meta.artist.take().or_else(|| clean(&tag.artist()?));
        meta.album = meta.album.take().or_else(|| clean(&tag.album()?));
        meta.genre = meta.genre.take().or_else(|| clean(&tag.genre()?));
        meta.album_artist = meta
            .album_artist
            .take()
            .or_else(|| clean(tag.get_string(ItemKey::AlbumArtist)?));
        meta.year = meta.year.or_else(|| tag.date().map(|date| date.year));
        meta.track_no = meta.track_no.or_else(|| tag.track());
        meta.disc_no = meta.disc_no.or_else(|| tag.disk());
    }
}

/// Trims a tag value. Blank values count as absent.
fn clean(text: &str) -> Option<String> {
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    (!text.is_empty()).then(|| text.to_string())
}

/// Splits names like `03 - Artist - Title [videoid]` into artist and title.
fn from_file_name(stem: &str) -> (Option<String>, String) {
    let mut name = stem.trim();

    // The 11-character video ID yt-dlp adds by default.
    if let Some((rest, id)) = name.strip_suffix(']').and_then(|n| n.rsplit_once(" [")) {
        let is_id = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if id.len() == 11 && id.chars().all(is_id) {
            name = rest.trim_end();
        }
    }

    // A track number needs a separator after it, so "99 Problems" stays whole.
    let digits = name.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=3).contains(&digits) {
        let rest = &name[digits..];
        if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(" - ")) {
            name = rest.trim_start();
        }
    }

    match name.split_once(" - ") {
        Some((artist, title)) if !artist.trim().is_empty() && !title.trim().is_empty() => {
            (Some(artist.trim().into()), title.trim().into())
        }
        _ if name.is_empty() => (None, stem.into()),
        _ => (None, name.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        let cases = [
            (
                "Daft Punk - One More Time",
                Some("Daft Punk"),
                "One More Time",
            ),
            ("03 - Artist - Title", Some("Artist"), "Title"),
            ("07. Title", None, "Title"),
            ("99 Problems", None, "99 Problems"),
            ("1999 - Remix", Some("1999"), "Remix"),
            ("Artist - Song [dQw4w9WgXcQ]", Some("Artist"), "Song"),
            (
                "Artist - Song [Remastered]",
                Some("Artist"),
                "Song [Remastered]",
            ),
            ("Щурците - Клетва", Some("Щурците"), "Клетва"),
            (" - ", None, "-"),
        ];
        for (stem, artist, title) in cases {
            assert_eq!(
                from_file_name(stem),
                (artist.map(String::from), title.to_string()),
                "{stem}"
            );
        }
    }
}
