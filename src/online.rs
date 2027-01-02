//! Looks up covers online: Deezer, then SoundCloud and YouTube through yt-dlp, then Apple's
//! iTunes search. None of them need an account.

use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::Agent;

use crate::ytdlp::{self, Hit};

const DEEZER: &str = "https://api.deezer.com/search";
const ITUNES: &str = "https://itunes.apple.com/search";
const LRCLIB: &str = "https://lrclib.net/api/search";

/// Deezer allows 50 requests in 5 seconds, Apple about 20 a minute.
const DEEZER_PAUSE: Duration = Duration::from_millis(250);
const ITUNES_PAUSE: Duration = Duration::from_millis(3200);
const MAX_PICTURE: u64 = 8 * 1024 * 1024;

/// Encoded pictures, as downloaded.
#[derive(Debug, Default)]
pub struct Found {
    pub cover: Option<Vec<u8>>,
    /// Of the first artist. Only from a result for this very song, so it can't be someone else
    /// of the same name.
    pub artist_picture: Option<Vec<u8>>,
    /// SoundCloud and YouTube were searched too, and not just the two catalogues.
    pub searched_uploads: bool,
}

/// Windows' own TLS and certificates, so there is nothing extra to ship.
fn agent(time_limit: Duration) -> Agent {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    let config = Agent::config_builder()
        .timeout_global(Some(time_limit))
        .tls_config(tls)
        .user_agent(concat!("Rustify/", env!("CARGO_PKG_VERSION")))
        .build();
    config.into()
}

/// A small text file.
pub fn text(url: &str) -> Result<String> {
    let mut reply = agent(Duration::from_secs(30)).get(url).call()?;
    Ok(reply.body_mut().read_to_string()?)
}

/// A file too big to hold in RAM.
pub fn big_file(url: &str) -> Result<impl std::io::Read> {
    let reply = agent(Duration::from_secs(15 * 60)).get(url).call()?;
    Ok(reply.into_body().into_reader())
}

pub struct Client {
    agent: Agent,
    deezer: String,
    itunes: String,
    last_deezer: Option<Instant>,
    last_itunes: Option<Instant>,
}

#[derive(Deserialize)]
struct DeezerReply {
    data: Vec<DeezerSong>,
}

#[derive(Deserialize)]
struct DeezerSong {
    title: String,
    artist: DeezerArtist,
    album: DeezerAlbum,
}

#[derive(Deserialize)]
struct DeezerArtist {
    name: String,
    picture_xl: Option<String>,
}

#[derive(Deserialize)]
struct DeezerAlbum {
    cover_xl: Option<String>,
}

#[derive(Deserialize)]
struct ItunesReply {
    results: Vec<ItunesSong>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItunesSong {
    track_name: Option<String>,
    artist_name: Option<String>,
    artwork_url100: Option<String>,
}

impl Default for Client {
    fn default() -> Self {
        Self::with_servers(DEEZER, ITUNES)
    }
}

impl Client {
    pub(crate) fn with_servers(deezer: &str, itunes: &str) -> Self {
        Self {
            agent: agent(Duration::from_secs(20)),
            deezer: deezer.into(),
            itunes: itunes.into(),
            last_deezer: None,
            last_itunes: None,
        }
    }

    /// An error means the lookup itself failed, for example without a connection. A song nobody
    /// knows is an empty result.
    ///
    /// `length` is the song's own, to tell it from remixes and other songs of the same name.
    pub fn look_up(
        &mut self,
        title: &str,
        artist: &str,
        length: Option<Duration>,
    ) -> Result<Found> {
        if let Some((cover, picture)) = self.on_deezer(title, artist)? {
            return Ok(Found {
                cover: Some(self.download(&cover)?),
                // Nice to have, so a failure here doesn't lose the cover.
                artist_picture: picture.and_then(|url| self.download(&url).ok()),
                searched_uploads: false,
            });
        }

        // Where most small artists are.
        let hits = ytdlp::search(&search_words(title, artist));
        let searched_uploads = hits.is_ok();
        if let Ok(hits) = hits {
            for picture in matches(title, artist, length, &hits) {
                if let Ok(cover) = self.download(picture) {
                    return Ok(Found {
                        cover: Some(cover),
                        artist_picture: None,
                        searched_uploads,
                    });
                }
            }
        }

        let cover = match self.on_itunes(title, artist)? {
            Some(url) => Some(self.download(&url)?),
            None => None,
        };
        Ok(Found {
            cover,
            artist_picture: None,
            searched_uploads,
        })
    }

    /// Where a song's cover is, for showing it without downloading it. `fits` tells whether a
    /// picture is the one the user knows. If none is, it is still better than nothing.
    ///
    /// `source` is the upload the song was downloaded from.
    pub fn cover_address(
        &mut self,
        (title, artist): (&str, &str),
        length: Option<Duration>,
        source: Option<&str>,
        fits: impl Fn(Vec<u8>) -> bool,
    ) -> Result<Option<String>> {
        let mut first = None;
        let mut check = |client: &Self, url: String| {
            let found = client.download(&url).is_ok_and(&fits);
            first.get_or_insert_with(|| url.clone());
            found.then_some(url)
        };
        if let Some((url, _)) = self.on_deezer(title, artist)? {
            if let Some(url) = check(self, url) {
                return Ok(Some(url));
            }
        }
        let own = source.and_then(|source| ytdlp::picture_of(source).ok().flatten());
        if let Some(url) = own.and_then(|url| check(self, url)) {
            return Ok(Some(url));
        }
        let hits = ytdlp::search(&search_words(title, artist)).unwrap_or_default();
        for url in matches(title, artist, length, &hits) {
            if let Some(url) = check(self, url.into()) {
                return Ok(Some(url));
            }
        }
        if let Some(url) = self.on_itunes(title, artist)? {
            if let Some(url) = check(self, url) {
                return Ok(Some(url));
            }
        }
        Ok(first)
    }

    /// The addresses of the cover and the first artist's picture.
    fn on_deezer(&mut self, title: &str, artist: &str) -> Result<Option<(String, Option<String>)>> {
        pause(&mut self.last_deezer, DEEZER_PAUSE);
        let query = search_words(title, artist);
        let reply: DeezerReply = self.ask(&self.deezer, &[("q", &query), ("limit", "15")])?;
        let mut songs = reply.data.into_iter();
        let song = songs.find(|song| is_same(title, artist, &song.title, &song.artist.name));
        Ok(song.and_then(|song| {
            // Without a picture, Deezer links to a blank one that has no ID in its address.
            let real = |url: &String| !url.contains("/artist//") && !url.contains("/cover//");
            let belongs = plain(lead(artist)) == plain(&song.artist.name);
            let picture = song.artist.picture_xl.filter(real).filter(|_| belongs);
            Some((song.album.cover_xl.filter(real)?, picture))
        }))
    }

    fn on_itunes(&mut self, title: &str, artist: &str) -> Result<Option<String>> {
        pause(&mut self.last_itunes, ITUNES_PAUSE);
        let query = search_words(title, artist);
        let fields = [
            ("term", query.as_str()),
            ("entity", "song"),
            ("limit", "15"),
        ];
        let reply: ItunesReply = self.ask(&self.itunes, &fields)?;
        let artwork = reply.results.into_iter().find_map(|song| {
            is_same(title, artist, &song.track_name?, &song.artist_name?)
                .then_some(song.artwork_url100)?
        });
        // The address holds the size, and bigger ones work too.
        Ok(artwork.map(|url| url.replace("100x100", "600x600")))
    }

    fn ask<T: for<'de> Deserialize<'de>>(&self, url: &str, query: &[(&str, &str)]) -> Result<T> {
        let request = self.agent.get(url).query_pairs(query.iter().copied());
        let text = request.call()?.body_mut().read_to_string()?;
        serde_json::from_str(&text).context("the music database gave an unexpected answer")
    }

    pub fn download(&self, url: &str) -> Result<Vec<u8>> {
        let local = cfg!(test) && url.starts_with("http://127.0.0.1");
        ensure!(
            url.starts_with("https://") || local,
            "refusing an insecure picture address"
        );
        let mut reply = self.agent.get(url).call()?;
        Ok(reply
            .body_mut()
            .with_config()
            .limit(MAX_PICTURE)
            .read_to_vec()?)
    }
}

/// A song in LRCLIB.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Words {
    pub track_name: String,
    pub artist_name: String,
    /// In seconds.
    pub duration: Option<f64>,
    #[serde(default)]
    pub instrumental: bool,
    pub plain_lyrics: Option<String>,
    pub synced_lyrics: Option<String>,
}

/// LRCLIB, the lyrics library. It needs no account.
pub struct Library {
    agent: Agent,
    address: String,
}

impl Default for Library {
    fn default() -> Self {
        Self::at(LRCLIB)
    }
}

impl Library {
    pub(crate) fn at(address: &str) -> Self {
        // For trying the app out against a stand-in.
        let address = match std::env::var("RUSTIFY_LYRICS") {
            Ok(other) if cfg!(debug_assertions) => other,
            _ => address.into(),
        };
        Self {
            agent: agent(Duration::from_secs(20)),
            address,
        }
    }

    pub fn search(&self, title: &str, artist: &str) -> Result<Vec<Words>> {
        let fields = [
            ("track_name", without_brackets(title)),
            ("artist_name", lead(artist).to_string()),
        ];
        let fields = fields.iter().map(|(name, value)| (*name, value.trim()));
        let request = self.agent.get(&self.address).query_pairs(fields);
        let text = request.call()?.body_mut().read_to_string()?;
        serde_json::from_str(&text).context("the lyrics library gave an unexpected answer")
    }
}

/// Whether two names are for the same song, and then whether they agree even in what stands in
/// brackets, such as "(remix)".
pub fn same_song(title: &str, artist: &str, other_title: &str, other_artist: &str) -> Option<bool> {
    is_same(title, artist, other_title, other_artist)
        .then(|| letters(title) == letters(other_title))
}

fn search_words(title: &str, artist: &str) -> String {
    format!("{} {}", without_brackets(title), lead(artist))
}

/// Waits until `gap` has passed since the last request to the same place.
fn pause(last: &mut Option<Instant>, gap: Duration) {
    if let Some(rest) = last.and_then(|last| gap.checked_sub(last.elapsed())) {
        std::thread::sleep(rest);
    }
    *last = Some(Instant::now());
}

/// Strict on purpose, because a wrong cover is worse than none.
fn is_same(title: &str, artist: &str, other_title: &str, other_artist: &str) -> bool {
    plain(title) == plain(other_title)
        && names(artist).any(|a| names(other_artist).any(|b| plain(a) == plain(b)))
}

/// Pictures of uploads that are this song, best first.
///
/// Titles there look like "artist - song (prod. someone)" and the uploader can be anyone, so the
/// length has to agree too.
fn matches<'a>(
    title: &str,
    artist: &str,
    length: Option<Duration>,
    hits: &'a [Hit],
) -> Vec<&'a str> {
    let wanted = plain(title);
    let mut found: Vec<(u8, &str)> = Vec::new();
    for hit in hits {
        let Some(picture) = hit.picture() else {
            continue;
        };
        let other = letters(&hit.title);
        if wanted.is_empty() || !other.contains(&wanted) {
            continue;
        }
        let off = match (length, hit.duration) {
            (Some(length), Some(other)) => Some((length.as_secs_f64() - other).abs()),
            _ => None,
        };
        let from = [hit.uploader.as_deref(), hit.channel.as_deref()];
        let from: String = from.into_iter().flatten().map(letters).collect();
        let credited = names(artist)
            .map(plain)
            .any(|name| !name.is_empty() && (other.contains(&name) || from.contains(&name)));
        // Long titles are as good as unique, so those don't need the artist as well.
        let distinctive = wanted.chars().count() >= 14;
        let rank = match off {
            Some(off) if off <= 1.5 && credited => 0,
            Some(off) if off <= 4.0 && credited => 1,
            Some(off) if off <= 2.0 && distinctive => 2,
            // Uploads are often cut or padded a little.
            Some(off) if off <= 12.0 && credited && distinctive => 3,
            None if credited && other.ends_with(&wanted) => 4,
            _ => continue,
        };
        found.push((rank, picture));
    }
    // Stable, so SoundCloud stays ahead of YouTube.
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, picture)| picture).collect()
}

/// The first artist in "A, B & C".
pub fn lead(artist: &str) -> &str {
    names(artist).next().unwrap_or(artist)
}

/// The separate artists in "A, B & C feat. D".
fn names(artist: &str) -> impl Iterator<Item = &str> {
    artist
        .split([',', '&', ';'])
        .flat_map(|part| part.split(" x "))
        .flat_map(|part| part.split(" feat. "))
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// Lowercase letters and digits only, without "(Official Video)" and the like.
fn plain(text: &str) -> String {
    let short = letters(&without_brackets(text));
    if short.is_empty() {
        letters(text)
    } else {
        short
    }
}

/// Lowercase letters and digits only.
pub fn letters(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn without_brackets(text: &str) -> String {
    let mut depth = 0;
    let mut kept = String::new();
    for c in text.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' if depth > 0 => depth -= 1,
            _ if depth == 0 => kept.push(c),
            _ => {}
        }
    }
    match kept.trim() {
        "" => text.trim().into(),
        kept => kept.into(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /// Answers requests by the first matching part of their address. Returns its own address.
    pub fn server(answers: Vec<(&'static str, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let own = address.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                while lines
                    .next()
                    .is_some_and(|line| line.is_ok_and(|line| !line.is_empty()))
                {}
                let answer = answers.iter().find(|(part, _)| request.contains(part));
                let (status, body) = match answer {
                    Some((_, body)) => match std::str::from_utf8(body) {
                        Ok(text) => ("200 OK", text.replace("HOST", &own).into_bytes()),
                        Err(_) => ("200 OK", body.clone()),
                    },
                    None => ("404 Not Found", Vec::new()),
                };
                let length = body.len();
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(&[head.as_bytes(), &body].concat());
            }
        });
        address
    }

    pub const DEEZER_SONGS: &str = r#"{"data":[
        {"title":"Angel","artist":{"name":"Massive Attack","picture_xl":"HOST/wrong"},
         "album":{"cover_xl":"HOST/wrong"}},
        {"title":"angel (Sped Up)","artist":{"name":"wifiskeleton","picture_xl":"HOST/face"},
         "album":{"cover_xl":"HOST/cover"}}],"total":2}"#;

    #[test]
    fn takes_the_right_song_from_deezer() -> Result<()> {
        let host = server(vec![
            ("/deezer", DEEZER_SONGS.into()),
            ("/cover", "cover".into()),
            ("/face", "face".into()),
        ]);
        let mut client = Client::with_servers(&format!("{host}/deezer"), &format!("{host}/itunes"));
        let found = client.look_up("angel", "wifiskeleton, aeter", None)?;
        assert_eq!(found.cover.as_deref(), Some(&b"cover"[..]));
        assert_eq!(found.artist_picture.as_deref(), Some(&b"face"[..]));
        Ok(())
    }

    #[test]
    fn prefers_the_cover_the_user_knows() -> Result<()> {
        let songs = r#"{"results":[{"trackName":"angel","artistName":"wifiskeleton",
            "artworkUrl100":"HOST/art/100x100bb.jpg"}]}"#;
        let host = server(vec![
            ("/deezer", DEEZER_SONGS.into()),
            ("/cover", "official".into()),
            ("/itunes", songs.into()),
            ("/art/600x600bb.jpg", "known".into()),
        ]);
        let mut client = Client::with_servers(&format!("{host}/deezer"), &format!("{host}/itunes"));
        let song = ("angel", "wifiskeleton");
        let mut look = |known: &'static [u8]| {
            let found = client.cover_address(song, None, None, |picture| picture == known);
            found.map(|url| url.map(|url| url.replace(&host, "")))
        };
        assert_eq!(look(b"official")?.as_deref(), Some("/cover"));
        assert_eq!(look(b"known")?.as_deref(), Some("/art/600x600bb.jpg"));
        assert_eq!(look(b"neither")?.as_deref(), Some("/cover"));
        Ok(())
    }

    #[test]
    fn falls_back_to_itunes_and_knows_when_to_give_up() -> Result<()> {
        let songs = r#"{"resultCount":1,"results":[{"trackName":"daisy","artistName":"wifiskeleton",
            "artworkUrl100":"HOST/art/100x100bb.jpg"}]}"#;
        let host = server(vec![
            ("/deezer", DEEZER_SONGS.into()),
            ("/itunes", songs.into()),
            ("/art/600x600bb.jpg", "big".into()),
        ]);
        let mut client = Client::with_servers(&format!("{host}/deezer"), &format!("{host}/itunes"));
        let found = client.look_up("daisy", "wifiskeleton", None)?;
        assert_eq!(found.cover.as_deref(), Some(&b"big"[..]));
        assert!(client
            .look_up("no such song", "wifiskeleton", None)?
            .cover
            .is_none());
        Ok(())
    }

    #[test]
    fn a_failed_lookup_is_an_error_and_not_a_miss() {
        let mut client = Client::with_servers("http://127.0.0.1:9/a", "http://127.0.0.1:9/b");
        assert!(client.look_up("angel", "wifiskeleton", None).is_err());
    }

    #[test]
    fn matches_uploads_by_name_and_length() {
        let hit = |title: &str, by: &str, seconds: f64, picture: &str| -> Hit {
            let json = serde_json::json!({
                "title": title, "uploader": by, "duration": seconds,
                "thumbnails": [{"url": picture}]
            });
            serde_json::from_value(json).unwrap()
        };
        let hits = [
            hit("angel (slowed)", "wifiskeleton", 80.0, "slowed"),
            hit("angel", "someone else", 62.0, "stranger"),
            hit("wifiskeleton - angel (reupload)", "archive", 64.5, "close"),
            hit("angel [prod. x]", "WifiSkeleton", 62.3, "exact"),
            hit("wifiskeleton - angels", "wifiskeleton", 200.0, "other song"),
        ];
        let length = Some(Duration::from_secs(62));
        assert_eq!(
            matches("angel", "wifiskeleton", length, &hits),
            ["exact", "close"]
        );

        let title = "i used to drown my neopets";
        let hits = [hit("I USED TO DROWN MY NEOPETS", "random", 121.0, "found")];
        let length = Some(Duration::from_secs(120));
        assert_eq!(matches(title, "wifiskeleton", length, &hits), ["found"]);
        assert!(matches(title, "wifiskeleton", Some(Duration::from_secs(90)), &hits).is_empty());
    }

    #[test]
    fn compares_names() {
        assert!(is_same(
            "Blue Bands (Official Music Video)",
            "Weiland",
            "blue bands",
            "WEILAND"
        ));
        assert!(is_same("whore", "wifiskeleton & aeter", "Whore!", "aeter"));
        assert!(!is_same("angel", "wifiskeleton", "angel", "Massive Attack"));
        assert!(!is_same("angel", "wifiskeleton", "angels", "wifiskeleton"));
        assert_eq!(plain("(intro)"), "intro");
    }
}
