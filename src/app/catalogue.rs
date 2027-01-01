//! The library in memory, and the ways it can be grouped and searched.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;

use super::models::CardItem;
use crate::db::{Library, Playlist, Track};
use crate::online::{lead, letters};
use crate::settings::Sort;

const SHELF: usize = 12;
/// Songs to try for a cover before settling for none.
const COVER_TRIES: usize = 12;

/// How far lengths in seconds may differ for a song to be the same.
const SAME_LENGTH: f64 = 5.0;

pub struct Catalogue {
    tracks: Arc<Vec<Track>>,
    by_id: HashMap<i64, usize>,
    /// Everyone with a song of their own, lowercase.
    solo: HashSet<String>,
    artists: Vec<CardItem>,
    albums: Vec<CardItem>,
    playlists: Vec<Playlist>,
    /// Songs by the upload they came from.
    downloads: HashMap<String, i64>,
    /// Songs by title, in lowercase letters only.
    titles: HashMap<String, Vec<usize>>,
}

impl Catalogue {
    pub fn load(library: &Library) -> Result<Self> {
        let (mut tracks, _) = library.search(&[], usize::MAX)?;
        tracks.retain(|track| !track.missing);
        let mut catalogue = Self::new(tracks, library.playlists()?);
        catalogue.downloads = library.downloads()?;
        Ok(catalogue)
    }

    fn new(tracks: Vec<Track>, playlists: Vec<Playlist>) -> Self {
        let solo = tracks
            .iter()
            .filter_map(|track| track.artist.as_deref())
            .filter(|artist| !artist.contains(", "))
            .map(str::to_lowercase)
            .collect();
        let mut titles: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, track) in tracks.iter().enumerate() {
            titles.entry(letters(&track.title)).or_default().push(index);
        }
        let mut catalogue = Self {
            downloads: HashMap::new(),
            titles,
            by_id: tracks
                .iter()
                .enumerate()
                .map(|(i, track)| (track.id, i))
                .collect(),
            tracks: Arc::new(tracks),
            solo,
            artists: Vec::new(),
            albums: Vec::new(),
            playlists,
        };
        catalogue.artists = catalogue.group_artists();
        catalogue.albums = catalogue.group_albums();
        catalogue
    }

    pub fn tracks(&self) -> &Arc<Vec<Track>> {
        &self.tracks
    }

    pub fn artists(&self) -> &[CardItem] {
        &self.artists
    }

    pub fn albums(&self) -> &[CardItem] {
        &self.albums
    }

    pub fn playlists(&self) -> &[Playlist] {
        &self.playlists
    }

    pub fn playlist(&self, id: i64) -> Option<&Playlist> {
        self.playlists.iter().find(|playlist| playlist.id == id)
    }

    /// After a playlist changed in the library.
    pub fn reload_playlists(&mut self, library: &Library) -> Result<()> {
        self.playlists = library.playlists()?;
        Ok(())
    }

    pub fn playlist_cards(&self) -> Vec<CardItem> {
        let card = |playlist: &Playlist| {
            let key = format!("playlist:{}", playlist.id);
            let songs = self.tracks_for(&key);
            self.card(key, &playlist.name, crate::count(songs.len()), &songs)
        };
        self.playlists.iter().map(card).collect()
    }

    pub fn index_of(&self, id: i64) -> Option<usize> {
        self.by_id.get(&id).copied()
    }

    pub fn get(&self, id: i64) -> Option<&Track> {
        self.tracks.get(self.index_of(id)?)
    }

    /// The song in the library that is the same as one online, if any.
    pub fn find_same(
        &self,
        source: &str,
        title: &str,
        artist: &str,
        seconds: Option<f64>,
    ) -> Option<i64> {
        if let Some(&id) = self.downloads.get(source) {
            return self.get(id).map(|track| track.id);
        }
        let title = letters(title);
        let artist = letters(lead(artist));
        let same = |track: &&Track| {
            let other = track.artist.as_deref().map(|name| letters(lead(name)));
            let length = track.duration_ms.map(|ms| ms as f64 / 1000.0);
            let as_long = length
                .zip(seconds)
                .is_none_or(|(a, b)| (a - b).abs() <= SAME_LENGTH);
            as_long && other.is_some_and(|other| other == artist)
        };
        let named = self.titles.get(&title).filter(|_| !title.is_empty())?;
        let mut tracks = named.iter().map(|&index| &self.tracks[index]);
        tracks.find(same).map(|track| track.id)
    }

    pub fn set_liked(&mut self, id: i64, liked: bool) {
        if let Some(index) = self.index_of(id) {
            Arc::make_mut(&mut self.tracks)[index].liked_at = liked.then(now);
        }
    }

    pub fn mark_played(&mut self, id: i64) {
        if let Some(index) = self.index_of(id) {
            Arc::make_mut(&mut self.tracks)[index].played_at = Some(now());
        }
    }

    /// The tracks behind a sidebar entry or card, in playing order.
    pub fn tracks_for(&self, section: &str) -> Vec<usize> {
        match section.split_once(':') {
            Some(("artist", name)) => {
                let name = name.to_lowercase();
                self.filter(|track| {
                    self.artists_of(track)
                        .iter()
                        .any(|artist| artist.to_lowercase() == name)
                })
            }
            Some(("playlist", id)) => {
                let playlist = id.parse().ok().and_then(|id| self.playlist(id));
                let tracks = playlist.map(|playlist| playlist.tracks.iter());
                tracks
                    .into_iter()
                    .flatten()
                    .filter_map(|&id| self.index_of(id))
                    .collect()
            }
            Some(("album", _)) => self.filter(|track| album_key(track).as_deref() == Some(section)),
            _ => match section {
                "liked" => self.newest(|track| track.liked_at),
                "recent" => self.newest(|track| track.played_at),
                _ => (0..self.tracks.len()).collect(),
            },
        }
    }

    /// Recently played songs, topped up with recently added ones.
    pub fn jump_back_in(&self) -> Vec<usize> {
        let mut shelf = self.newest(|track| track.played_at);
        shelf.truncate(SHELF);
        for index in self.newest(|track| Some((track.added_at, track.mtime))) {
            if shelf.len() >= SHELF {
                break;
            }
            if !shelf.contains(&index) {
                shelf.push(index);
            }
        }
        shelf
    }

    /// Songs containing every word, with matching titles first.
    pub fn search(&self, query: &str) -> Vec<usize> {
        let query = query.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let mut found: Vec<(u8, usize)> = Vec::new();
        for (index, track) in self.tracks.iter().enumerate() {
            let title = track.title.to_lowercase();
            let rest =
                [&track.artist, &track.album].map(|t| t.as_deref().unwrap_or("").to_lowercase());
            let matches =
                |word: &&str| title.contains(word) || rest.iter().any(|t| t.contains(word));
            if words.iter().all(matches) {
                let rank = match title.find(query.trim()) {
                    Some(0) => 0,
                    Some(_) => 1,
                    None => 2,
                };
                found.push((rank, index));
            }
        }
        found.sort();
        found.into_iter().map(|(_, index)| index).collect()
    }

    /// Keeps the songs of a list that contain every word, in their order.
    pub fn narrow(&self, songs: &mut Vec<usize>, query: &str) {
        let query = query.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        if words.is_empty() {
            return;
        }
        songs.retain(|&index| {
            let track = &self.tracks[index];
            let texts = [
                Some(&track.title),
                track.artist.as_ref(),
                track.album.as_ref(),
            ];
            let texts = texts.map(|text| text.map_or(String::new(), |text| text.to_lowercase()));
            words
                .iter()
                .all(|word| texts.iter().any(|text| text.contains(word)))
        });
    }

    pub fn sort(&self, songs: &mut [usize], by: Sort) {
        let track = |&index: &usize| &self.tracks[index];
        let title = |index: &usize| track(index).title.to_lowercase();
        match by {
            Sort::Own => {}
            Sort::Title => songs.sort_by_cached_key(title),
            Sort::Artist => songs.sort_by_cached_key(|index| {
                let artist = track(index).artist.as_ref().map(|a| a.to_lowercase());
                (artist.is_none(), artist, title(index))
            }),
            Sort::Newest => songs.sort_by_key(|index| std::cmp::Reverse(track(index).added_at)),
            Sort::Length => songs.sort_by_key(|index| track(index).duration_ms.unwrap_or(i64::MAX)),
        }
    }

    pub fn artist_key(&self, id: i64) -> Option<String> {
        let artists = self.artists_of(self.get(id)?);
        Some(format!("artist:{}", artists.first()?))
    }

    pub fn album_key_of(&self, id: i64) -> Option<String> {
        album_key(self.get(id)?)
    }

    /// Splits "A, B" when at least one of them is known on their own, so names that contain a
    /// comma stay whole.
    fn artists_of<'a>(&self, track: &'a Track) -> Vec<&'a str> {
        let Some(artist) = track.artist.as_deref() else {
            return Vec::new();
        };
        let parts: Vec<&str> = artist.split(", ").map(str::trim).collect();
        if parts
            .iter()
            .any(|part| self.solo.contains(&part.to_lowercase()))
        {
            parts
        } else {
            vec![artist]
        }
    }

    fn filter(&self, keep: impl Fn(&Track) -> bool) -> Vec<usize> {
        (0..self.tracks.len())
            .filter(|&i| keep(&self.tracks[i]))
            .collect()
    }

    fn newest<T: Ord>(&self, when: impl Fn(&Track) -> Option<T>) -> Vec<usize> {
        let mut dated: Vec<_> = (0..self.tracks.len())
            .filter_map(|i| Some((when(&self.tracks[i])?, i)))
            .collect();
        dated.sort_by(|a, b| b.cmp(a));
        dated.into_iter().map(|(_, i)| i).collect()
    }

    fn group_artists(&self) -> Vec<CardItem> {
        let mut groups: BTreeMap<String, (&str, Vec<usize>)> = BTreeMap::new();
        for (index, track) in self.tracks.iter().enumerate() {
            for artist in self.artists_of(track) {
                let group = groups.entry(artist.to_lowercase());
                group.or_insert_with(|| (artist, Vec::new())).1.push(index);
            }
        }
        let mut groups: Vec<_> = groups.into_values().collect();
        // Stable, so equal counts stay in alphabetical order.
        groups.sort_by_key(|(_, songs)| std::cmp::Reverse(songs.len()));
        let card = |(name, songs): (&str, Vec<usize>)| {
            self.card(
                format!("artist:{name}"),
                name,
                crate::count(songs.len()),
                &songs,
            )
        };
        groups.into_iter().map(card).collect()
    }

    /// Only albums with more than one song here, since singles would bury them.
    fn group_albums(&self) -> Vec<CardItem> {
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, track) in self.tracks.iter().enumerate() {
            if let Some(key) = album_key(track) {
                groups.entry(key).or_default().push(index);
            }
        }
        let card = |(key, songs): (String, Vec<usize>)| {
            let first = &self.tracks[songs[0]];
            let by = first.album_artist.as_deref().unwrap_or(artist_name(first));
            let subtitle = format!("{by}, {}", crate::count(songs.len()));
            self.card(
                key,
                first.album.as_deref().unwrap_or_default(),
                subtitle,
                &songs,
            )
        };
        groups
            .into_iter()
            .filter(|(_, songs)| songs.len() > 1)
            .map(card)
            .collect()
    }

    fn card(&self, key: String, title: &str, subtitle: String, songs: &[usize]) -> CardItem {
        CardItem {
            seed: super::seed(&key),
            key,
            title: title.into(),
            subtitle,
            artist: None,
            songs: songs.iter().take(COVER_TRIES).copied().collect(),
        }
    }
}

pub fn artist_name(track: &Track) -> &str {
    track.artist.as_deref().unwrap_or("Unknown artist")
}

fn album_key(track: &Track) -> Option<String> {
    let album = track.album.as_deref()?.to_lowercase();
    let by = track
        .album_artist
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    Some(format!("album:{album}\u{1f}{by}"))
}

/// For example "150 songs, 2 hr 53 min".
pub fn summary<'a>(tracks: impl Iterator<Item = &'a Track>) -> String {
    let (mut count, mut length) = (0, 0);
    for track in tracks {
        count += 1;
        length += track.duration_ms.unwrap_or(0);
    }
    let songs = if count == 1 { "song" } else { "songs" };
    let minutes = (length + 30_000) / 60_000;
    match (count, minutes / 60) {
        (0, _) => "No songs".into(),
        (_, 0) => format!("{count} {songs}, {minutes} min"),
        (_, hours) => format!("{count} {songs}, {hours} hr {} min", minutes % 60),
    }
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |time| time.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: i64, title: &str, artist: &str, album: &str) -> Track {
        Track {
            id,
            title: title.into(),
            artist: Some(artist.into()),
            album: Some(album.into()),
            album_artist: None,
            codec: "mp3".into(),
            duration_ms: Some(60_000),
            missing: false,
            volume: String::new(),
            rel_path: String::new(),
            mtime: 0,
            added_at: id,
            liked_at: None,
            played_at: None,
        }
    }

    fn catalogue() -> Catalogue {
        let tracks = vec![
            track(1, "angel", "wifi", "angel"),
            track(2, "be nice", "helen, stacy", "Lovefool"),
            track(3, "that girl", "Helen", "lovefool"),
            track(4, "See You Again", "Tyler, The Creator", "Flower Boy"),
        ];
        let playlist = Playlist {
            id: 7,
            name: "mix".into(),
            tracks: vec![4, 99, 1],
        };
        Catalogue::new(tracks, vec![playlist])
    }

    #[test]
    fn narrows_and_sorts_lists() {
        let catalogue = catalogue();
        let narrowed = |query: &str| {
            let mut songs = vec![3, 1, 2, 0];
            catalogue.narrow(&mut songs, query);
            songs
        };
        assert_eq!(narrowed("LOVE helen"), [1, 2]);
        assert_eq!(narrowed(" "), [3, 1, 2, 0]);
        assert!(narrowed("nothing").is_empty());
        let mut songs = vec![3, 1, 2, 0];
        catalogue.sort(&mut songs, Sort::Own);
        assert_eq!(songs, [3, 1, 2, 0]);
        catalogue.sort(&mut songs, Sort::Title);
        assert_eq!(songs, [0, 1, 3, 2]);
        catalogue.sort(&mut songs, Sort::Artist);
        assert_eq!(songs, [2, 1, 3, 0]);
    }

    #[test]
    fn groups_artists_and_albums() {
        let catalogue = catalogue();
        let names: Vec<_> = catalogue
            .artists()
            .iter()
            .map(|a| a.title.as_str())
            .collect();
        assert_eq!(names, ["helen", "stacy", "Tyler, The Creator", "wifi"]);
        assert_eq!(catalogue.tracks_for("artist:helen"), [1, 2]);

        // Singles are left out, and upper and lower case are the same album.
        assert_eq!(catalogue.albums().len(), 1);
        assert_eq!(catalogue.tracks_for(&catalogue.albums()[0].key), [1, 2]);
    }

    #[test]
    fn playlists_skip_missing_songs() {
        let catalogue = catalogue();
        assert_eq!(catalogue.tracks_for("playlist:7"), [3, 0]);
        assert!(catalogue.tracks_for("playlist:8").is_empty());
        assert_eq!(catalogue.playlist_cards()[0].subtitle, "2 tracks");
    }

    #[test]
    fn searches_and_ranks() {
        let catalogue = catalogue();
        // A title that starts with the query, then titles containing it, then the rest.
        assert_eq!(catalogue.search("a"), [0, 2, 3, 1]);
        assert_eq!(catalogue.search("HELEN girl"), [2]);
        assert!(catalogue.search("nothing like this").is_empty());
    }

    #[test]
    fn remembers_likes_and_plays() {
        let mut catalogue = catalogue();
        catalogue.set_liked(3, true);
        assert_eq!(catalogue.tracks_for("liked"), [2]);
        catalogue.set_liked(3, false);
        assert!(catalogue.tracks_for("liked").is_empty());

        // Played first, then the newest additions.
        catalogue.mark_played(1);
        assert_eq!(catalogue.jump_back_in(), [0, 3, 2, 1]);
    }
}
