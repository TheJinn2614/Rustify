//! Turns an exported Spotify playlist into songs to download, and decides which uploads are
//! certain enough to take without asking.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::online::{lead, letters};
use crate::ytdlp::{self, Hit, Site};

/// How far an upload's length may be off, in seconds. YouTube rounds to whole ones.
const SAME_LENGTH: f64 = 2.0;
/// How far off it may be to still be worth asking about.
const CLOSE_LENGTH: f64 = 12.0;
/// Most uploads to choose from for one song.
const MOST_OPTIONS: usize = 5;

/// A line of the exported list.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Song {
    pub title: String,
    pub artists: Vec<String>,
    pub album: Option<String>,
    /// In seconds.
    pub length: Option<f64>,
    pub cover: Option<String>,
    /// Names this very recording.
    pub isrc: Option<String>,
    /// It was the user's own file, and not on Spotify.
    pub local: bool,
}

/// An upload that may be a song.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Upload {
    pub link: String,
    pub source: String,
    pub title: String,
    pub by: String,
    pub site: Site,
    pub length: Option<f64>,
    pub picture: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// Without a doubt this song, best first.
    pub certain: Vec<Upload>,
    /// Could be it, best first.
    pub options: Vec<Upload>,
}

/// Reads a playlist saved by Exportify.
pub fn read(text: &str) -> Result<Vec<Song>> {
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .from_reader(text.trim_start_matches('\u{feff}').as_bytes());
    let headers = reader.headers()?.clone();
    let column = |names: &[&str]| {
        let found = |header: &str| names.iter().any(|name| header.eq_ignore_ascii_case(name));
        headers.iter().position(found)
    };
    let title = column(&["Track Name"]).context("this is not a playlist from Exportify")?;
    let artists = column(&["Artist Name(s)", "Artist Names"])
        .context("this is not a playlist from Exportify")?;
    let uri = column(&["Track URI", "Spotify URI"]);
    let album = column(&["Album Name"]);
    let length = column(&["Track Duration (ms)", "Duration (ms)"]);
    let cover = column(&["Album Image URL"]);
    let isrc = column(&["ISRC"]);

    let mut songs = Vec::new();
    for line in reader.records() {
        let line = line?;
        let get = |column: Option<usize>| {
            let text = line.get(column?)?.trim();
            (!text.is_empty()).then(|| text.to_string())
        };
        let Some(mut title) = get(Some(title)) else {
            continue;
        };
        let local = get(uri).is_some_and(|uri| uri.starts_with("spotify:local:"));
        let mut artists = get(Some(artists)).map_or_else(Vec::new, |names| split_names(&names));
        // Files without tags carry the artist in their title.
        if artists.is_empty() {
            if let Some((artist, rest)) = title.split_once(" - ") {
                artists = vec![artist.trim().into()];
                title = rest.trim().into();
            }
        }
        songs.push(Song {
            title,
            artists,
            album: get(album),
            length: get(length)
                .and_then(|ms| ms.parse::<f64>().ok())
                .filter(|&ms| ms > 0.0)
                .map(|ms| ms / 1000.0),
            cover: get(cover).filter(|url| url.starts_with("https://")),
            isrc: get(isrc),
            local,
        });
    }
    ensure!(!songs.is_empty(), "there are no songs in it");
    Ok(songs)
}

/// Splits "a, b", where commas that belong to a name are written as "\,".
fn split_names(text: &str) -> Vec<String> {
    let mut names = vec![String::new()];
    let mut letters = text.chars();
    while let Some(letter) = letters.next() {
        match letter {
            '\\' => names.last_mut().unwrap().extend(letters.next()),
            ',' | ';' => names.push(String::new()),
            letter => names.last_mut().unwrap().push(letter),
        }
    }
    let names = names.iter().map(|name| name.trim());
    names.filter(|n| !n.is_empty()).map(Into::into).collect()
}

impl Song {
    pub fn artist(&self) -> String {
        self.artists.join(", ")
    }

    /// Artist and title, as people search for them.
    fn words(&self) -> String {
        let artist = self.artists.first().map_or("", |name| lead(name));
        let words = format!("{artist} {}", core(&self.title));
        // Exact text comes back with the results, so nothing in it may change on the way.
        let words: Vec<&str> = words.split_whitespace().collect();
        words.join(" ")
    }

    /// Sorts one site's results. Only the artist's own upload with the same title and length is
    /// certain. Others can be a clean version or a bad copy, which nothing here could tell.
    fn judge<'a>(&self, hits: impl IntoIterator<Item = &'a Hit>) -> Found {
        let mut certain = Vec::new();
        let mut options: Vec<(u8, f64, Upload)> = Vec::new();
        for hit in hits {
            let Some(upload) = Upload::new(hit) else {
                continue;
            };
            let known = |other: &Upload| other.source == upload.source;
            if certain.iter().any(known) || options.iter().any(|(_, _, other)| known(other)) {
                continue;
            }
            let off = match (self.length, hit.duration) {
                (Some(a), Some(b)) => (a - b).abs(),
                _ => f64::INFINITY,
            };
            let same_title = self.is_title(hit);
            let official = self.is_official(hit);
            let credited = official || self.is_credited(hit);
            if off <= SAME_LENGTH && same_title && official {
                certain.push(upload);
                continue;
            }
            let wanted = tight(&self.title);
            let similar = same_title || !wanted.is_empty() && tight(&hit.title).contains(&wanted);
            if similar && credited && (off <= CLOSE_LENGTH || hit.duration.is_none()) {
                let rank = 2 * !same_title as u8 + (off > SAME_LENGTH) as u8;
                options.push((rank, off, upload));
            }
        }
        options.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        Found {
            certain,
            options: options.into_iter().map(|(_, _, upload)| upload).collect(),
        }
    }

    /// Whether an upload has exactly this title. "x (slowed)" and "x" are different titles.
    fn is_title(&self, hit: &Hit) -> bool {
        let wanted = tight(&self.title);
        let same = |title: &str| {
            if wanted.is_empty() {
                // Nothing but symbols.
                title.trim() == self.title.trim()
            } else {
                tight(title) == wanted
            }
        };
        let (title, artist) = hit.names();
        // "angel - slowed" comes apart into an artist and a title only if one of them is ours.
        same(&hit.title) || same(&title) && (self.is_artist(&artist) || title == hit.title)
    }

    fn is_artist(&self, name: &str) -> bool {
        let name = letters(name);
        !name.is_empty() && self.artists.iter().any(|artist| letters(artist) == name)
    }

    /// Whether the artist posted it, or YouTube did on their behalf.
    fn is_official(&self, hit: &Hit) -> bool {
        let by = [hit.channel.as_deref(), hit.uploader.as_deref()];
        by.into_iter().flatten().any(|name| {
            let name = name.trim();
            let name = name.strip_suffix(" - Topic").unwrap_or(name);
            self.is_artist(name) || name.strip_suffix("VEVO").is_some_and(|n| self.is_artist(n))
        })
    }

    /// Whether the artist is named anywhere on it.
    fn is_credited(&self, hit: &Hit) -> bool {
        let (_, artist) = hit.names();
        let by = [hit.channel.as_deref(), hit.uploader.as_deref()];
        let mut text = letters(&hit.title);
        for name in by.into_iter().flatten().chain([artist.as_str()]) {
            text.push(' ');
            text.push_str(&letters(name));
        }
        self.artists.iter().any(|artist| {
            let artist = letters(artist);
            !artist.is_empty() && text.contains(&artist)
        })
    }
}

impl Upload {
    fn new(hit: &Hit) -> Option<Self> {
        let by = hit.uploader.as_deref().or(hit.channel.as_deref());
        Some(Self {
            link: hit.link()?.into(),
            source: hit.source()?,
            title: hit.title.clone(),
            by: by.unwrap_or_default().into(),
            site: hit.site()?,
            length: hit.duration,
            picture: hit.small_picture().map(Into::into),
        })
    }
}

impl Found {
    /// Adds what another site had.
    pub fn add(&mut self, other: Found) {
        self.certain.extend(other.certain);
        self.options.extend(other.options);
        self.options.truncate(MOST_OPTIONS);
    }
}

/// A title without guests, producers and "(Official Video)", which say nothing about which
/// recording it is. Everything else stays, such as "live" and "slowed".
fn core(title: &str) -> String {
    const ASIDES: [&str; 8] = [
        "feat",
        "ft",
        "featuring",
        "prod",
        "produced",
        "w/",
        "with",
        "explicit",
    ];
    let starts_aside = |text: &str| {
        let text = text.trim().to_lowercase();
        let word = text.split([' ', '.', ':']).next().unwrap_or_default();
        ASIDES.contains(&word) || text.starts_with("w/")
    };
    let title = ytdlp::without_noise(title);
    let mut kept = String::new();
    let mut rest = title.as_str();
    while let Some(start) = rest.find(['(', '[']) {
        let close = if rest[start..].starts_with('(') {
            ')'
        } else {
            ']'
        };
        let Some(end) = rest[start..].find(close).map(|end| start + end) else {
            break;
        };
        kept.push_str(&rest[..start]);
        if !starts_aside(&rest[start + 1..end]) {
            kept.push_str(&rest[start..=end]);
        }
        rest = &rest[end + 1..];
    }
    kept.push_str(rest);
    // The same without brackets, at the end.
    let lower = kept.to_lowercase();
    let cut = [
        " feat. ",
        " feat ",
        " ft. ",
        " ft ",
        " prod. ",
        " prod by ",
        " (prod",
    ]
    .iter()
    .filter_map(|sign| lower.find(sign))
    .min()
    .filter(|&at| at > 0 && lower.len() == kept.len());
    let kept = cut.map_or(kept.as_str(), |at| &kept[..at]).trim();
    if kept.is_empty() {
        title.trim().into()
    } else {
        kept.into()
    }
}

fn tight(title: &str) -> String {
    letters(&core(title))
}

/// Looks several songs up on one site in one go, which is much quicker than one by one.
pub fn find(site: Site, songs: &[Song], stop: &AtomicBool) -> Result<Vec<Found>> {
    let code = |song: &Song| song.isrc.clone().filter(|_| site == Site::YouTube);
    let mut queries = Vec::new();
    for song in songs {
        queries.push((song.words(), 8));
        queries.extend(code(song).map(|code| (code, 3)));
    }
    queries.dedup();
    let mut answers: HashMap<String, Vec<Hit>> = HashMap::new();
    ytdlp::search_many(site, &queries, stop, |query, hit| {
        answers.entry(query).or_default().push(hit);
    })?;
    Ok(songs
        .iter()
        .map(|song| {
            let by_code = code(song).and_then(|code| answers.get(&code));
            let by_name = answers.get(&song.words());
            song.judge(by_code.into_iter().chain(by_name).flatten())
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: &str, title: &str, by: &str, length: f64) -> Hit {
        let text = serde_json::json!({
            "id": id, "title": title, "uploader": by, "duration": length,
            "webpage_url": format!("https://soundcloud.com/x/{id}"),
        });
        serde_json::from_value(text).unwrap()
    }

    fn song(title: &str, artists: &[&str], length: f64) -> Song {
        Song {
            title: title.into(),
            artists: artists.iter().map(|name| name.to_string()).collect(),
            length: Some(length),
            ..Song::default()
        }
    }

    #[test]
    fn reads_exported_playlists() -> Result<()> {
        let text = "\u{feff}\"Track URI\",\"Track Name\",\"Artist Name(s)\",\"Album Name\",\"Album Image URL\",\"Track Duration (ms)\",\"ISRC\"
\"spotify:track:1\",\"or \"\"sumn\"\"\",\"xenx, jaydes\",\"or sumn\",\"https://i.scdn.co/image/1\",\"160026\",\"QZ1\"
\"spotify:local:a:b:c:85\",\"w\",\"wifiskeleton\\, i wanna be\",\"w\",\"\",\"85000\",\"\"
\"spotify:local:::c:132\",\"Weiland - Blue Bands (Official Music Video 1080p)\",\"\",\"\",\"\",\"132000\",\"\"
";
        let songs = read(text)?;
        assert_eq!(songs.len(), 3);
        assert_eq!(songs[0].title, "or \"sumn\"");
        assert_eq!(songs[0].artists, ["xenx", "jaydes"]);
        assert_eq!(songs[0].length, Some(160.026));
        assert!(!songs[0].local && songs[1].local);
        assert_eq!(songs[1].artists, ["wifiskeleton, i wanna be"]);
        assert_eq!(songs[2].artists, ["Weiland"]);
        assert_eq!(songs[2].title, "Blue Bands (Official Music Video 1080p)");
        assert!(read("a,b\n1,2").is_err());
        assert!(read("").is_err());
        Ok(())
    }

    #[test]
    fn takes_only_what_is_certain() {
        let wanted = song("drama queen", &["jaydes"], 102.7);
        let certain = |title: &str, by: &str, length: f64| {
            let found = wanted.judge(&[hit("1", title, by, length)]);
            assert!(found.certain.len() + found.options.len() <= 1);
            (found.certain.len(), found.options.len())
        };
        // The artist's own upload, however it is written.
        assert_eq!(certain("drama queen", "jaydes", 102.7), (1, 0));
        assert_eq!(certain("Drama Queen (prod. x)", "Jaydes", 103.0), (1, 0));
        assert_eq!(
            certain("jaydes - drama queen (Official Audio)", "jaydes", 102.0),
            (1, 0)
        );
        assert_eq!(certain("drama queen", "jaydes - Topic", 103.0), (1, 0));
        assert_eq!(
            certain("drama queen ft. someone", "jaydesVEVO", 103.0),
            (1, 0)
        );
        // Likely, so the user decides.
        assert_eq!(certain("jaydes - drama queen", "reposts", 102.7), (0, 1));
        assert_eq!(certain("drama queen", "jaydes", 110.0), (0, 1));
        assert_eq!(certain("drama queen (slowed)", "jaydes", 103.0), (0, 1));
        assert_eq!(certain("drama queen (clean)", "jaydes", 102.7), (0, 1));
        assert_eq!(certain("drama queen - live", "jaydes", 102.7), (0, 1));
        // Something else.
        assert_eq!(certain("drama queen", "someone", 102.7), (0, 0));
        assert_eq!(certain("drama queen", "jaydes", 160.0), (0, 0));
        assert_eq!(certain("another song", "jaydes", 102.7), (0, 0));
    }

    #[test]
    fn keeps_versions_apart() {
        let live = song("Calling My Name - Live", &["A"], 200.0);
        let found = live.judge(&[
            hit("1", "Calling My Name", "A", 200.0),
            hit("2", "Calling My Name (Live)", "A", 200.5),
        ]);
        assert_eq!(found.certain.len(), 1);
        assert_eq!(found.certain[0].source, "SoundCloud:2");

        let symbols = song("!!!", &["A"], 60.0);
        let found = symbols.judge(&[hit("1", "???", "A", 60.0), hit("2", "!!!", "A", 60.0)]);
        assert_eq!(found.certain.len(), 1);
    }

    #[test]
    fn asks_about_uploads_by_others() {
        let wanted = song("NEW ROCKS", &["Sematary", "Ghost Mountain"], 315.0);
        let label = hit("1", "Sematary - NEW ROCKS", "Haunted Mound", 315.0);
        let other = hit("2", "unrelated", "x", 315.0);
        let found = wanted.judge(&[label.clone(), other, label]);
        assert_eq!((found.certain.len(), found.options.len()), (0, 1));
    }

    #[test]
    fn strips_only_asides() {
        let cases = [
            ("a (feat. b)", "a"),
            ("a ft. b", "a"),
            ("a [prod. c] (Official Video)", "a"),
            ("a (slowed + reverb)", "a (slowed + reverb)"),
            ("a (With You)", "a"),
            ("without me", "without me"),
            ("(feat. b)", "(feat. b)"),
            ("Щурците ft. б", "Щурците"),
        ];
        for (title, expected) in cases {
            assert_eq!(core(title), expected, "{title}");
        }
    }
}
