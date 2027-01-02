//! The SQLite library. Track paths are stored relative to their volume.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use anyhow::{ensure, Result};
use rusqlite::{params, Connection};

use crate::loudness::Level;
use crate::tags::Metadata;

/// Bump this and add a step in `migrate` whenever the tables change.
const SCHEMA_VERSION: i64 = 6;

const SCHEMA_V1: &str = "
CREATE TABLE volumes (
    id      INTEGER PRIMARY KEY,
    serial  TEXT NOT NULL UNIQUE,
    label   TEXT NOT NULL
);

-- Folders the user asked to index.
CREATE TABLE roots (
    volume_id  INTEGER NOT NULL REFERENCES volumes(id),
    rel_path   TEXT NOT NULL,
    PRIMARY KEY (volume_id, rel_path)
) WITHOUT ROWID;

CREATE TABLE tracks (
    id            INTEGER PRIMARY KEY,
    volume_id     INTEGER NOT NULL REFERENCES volumes(id),
    rel_path      TEXT NOT NULL,
    size          INTEGER NOT NULL,
    mtime_ms      INTEGER NOT NULL,
    codec         TEXT NOT NULL,
    title         TEXT NOT NULL,
    artist        TEXT,
    album         TEXT,
    album_artist  TEXT,
    genre         TEXT,
    year          INTEGER,
    track_no      INTEGER,
    disc_no       INTEGER,
    duration_ms   INTEGER,
    bitrate_kbps  INTEGER,
    sample_rate   INTEGER,
    channels      INTEGER,
    tagged        INTEGER NOT NULL,
    missing       INTEGER NOT NULL DEFAULT 0,
    added_at      INTEGER NOT NULL DEFAULT (unixepoch()),
    -- Lowercased by Rust, because SQLite only folds ASCII letters.
    search_text   TEXT NOT NULL,
    UNIQUE (volume_id, rel_path)
);
";

const SCHEMA_V2: &str = "
ALTER TABLE tracks ADD COLUMN liked_at INTEGER;
ALTER TABLE tracks ADD COLUMN played_at INTEGER;
ALTER TABLE tracks ADD COLUMN play_count INTEGER NOT NULL DEFAULT 0;
";

const SCHEMA_V3: &str = "
CREATE TABLE playlists (
    id    INTEGER PRIMARY KEY,
    name  TEXT NOT NULL
);

CREATE TABLE playlist_tracks (
    id           INTEGER PRIMARY KEY,
    playlist_id  INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    track_id     INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    UNIQUE (playlist_id, track_id)
);
";

const SCHEMA_V4: &str = "
ALTER TABLE playlist_tracks ADD COLUMN position INTEGER NOT NULL DEFAULT 0;
UPDATE playlist_tracks SET position = id;

-- Which upload a song was downloaded from, such as 'YouTube:dQw4w9WgXcQ'.
CREATE TABLE downloads (
    source    TEXT PRIMARY KEY,
    track_id  INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE
) WITHOUT ROWID;
";

const SCHEMA_V5: &str = "
-- How loud each song is, for the version of its file with this date. Without a loudness it
-- couldn't be measured.
CREATE TABLE levels (
    track_id  INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    mtime_ms  INTEGER NOT NULL,
    loudness  REAL,
    peak      REAL,
    start_ms  INTEGER,
    end_ms    INTEGER
);

-- Where a song's cover is on the internet. Empty if it was looked for and isn't there.
CREATE TABLE cover_links (
    track_id  INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    address   TEXT NOT NULL
);
";

/// The first ones were not compared with the cover the user knows.
const SCHEMA_V6: &str = "DELETE FROM cover_links;";

pub struct Library {
    conn: Connection,
}

pub struct KnownFile {
    pub id: i64,
    pub missing: bool,
    size: i64,
    mtime: i64,
}

impl KnownFile {
    pub fn is_current(&self, size: i64, mtime: i64) -> bool {
        !self.missing && self.size == size && self.mtime == mtime
    }
}

pub struct NewTrack {
    pub rel_path: String,
    pub size: i64,
    pub mtime: i64,
    pub meta: Metadata,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub id: i64,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub codec: String,
    pub duration_ms: Option<i64>,
    pub missing: bool,
    /// Serial of the volume holding the file.
    pub volume: String,
    /// Path of the file on that volume.
    pub rel_path: String,
    /// Changes when the file does.
    pub mtime: i64,
    pub added_at: i64,
    pub liked_at: Option<i64>,
    pub played_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Playlist {
    pub id: i64,
    pub name: String,
    /// Track IDs in order, including ones whose file is missing.
    pub tracks: Vec<i64>,
}

pub struct Stats {
    pub tracks: i64,
    pub artists: i64,
    pub albums: i64,
    pub duration_ms: i64,
    pub bytes: i64,
    pub untagged: i64,
    pub missing: i64,
    pub codecs: Vec<(String, i64)>,
    /// Serial, label and track count.
    pub volumes: Vec<(String, String, i64)>,
}

impl Library {
    /// Lets go of the pages it keeps in RAM.
    pub fn tidy(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory");
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    pub fn upsert_volume(&self, serial: &str, label: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "INSERT INTO volumes (serial, label) VALUES (?1, ?2)
             ON CONFLICT (serial) DO UPDATE SET label = excluded.label
             RETURNING id",
            [serial, label],
            |row| row.get(0),
        )?)
    }

    pub fn add_root(&self, volume_id: i64, rel_path: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO roots (volume_id, rel_path) VALUES (?1, ?2)",
            params![volume_id, rel_path],
        )?;
        Ok(())
    }

    /// Every indexed file below a folder, keyed by path. An empty folder means the whole volume.
    pub fn known_files(&self, volume_id: i64, folder: &str) -> Result<HashMap<String, KnownFile>> {
        let prefix = if folder.is_empty() {
            String::new()
        } else {
            format!(r"{folder}\")
        };
        let mut statement = self.conn.prepare(
            "SELECT rel_path, id, size, mtime_ms, missing FROM tracks
             WHERE volume_id = ?1 AND substr(rel_path, 1, length(?2)) = ?2",
        )?;
        let rows = statement.query_map(params![volume_id, prefix], |row| {
            let file = KnownFile {
                id: row.get(1)?,
                size: row.get(2)?,
                mtime: row.get(3)?,
                missing: row.get(4)?,
            };
            Ok((row.get(0)?, file))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Adds tracks, or refreshes them in place so their ID and added date are kept.
    pub fn save_tracks(&mut self, volume_id: i64, tracks: &[NewTrack]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut statement = tx.prepare_cached(
                "INSERT INTO tracks (
                    volume_id, rel_path, size, mtime_ms, codec, title, artist, album,
                    album_artist, genre, year, track_no, disc_no, duration_ms,
                    bitrate_kbps, sample_rate, channels, tagged, search_text
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                           ?15, ?16, ?17, ?18, ?19)
                 ON CONFLICT (volume_id, rel_path) DO UPDATE SET
                    size = excluded.size, mtime_ms = excluded.mtime_ms,
                    codec = excluded.codec, title = excluded.title,
                    artist = excluded.artist, album = excluded.album,
                    album_artist = excluded.album_artist, genre = excluded.genre,
                    year = excluded.year, track_no = excluded.track_no,
                    disc_no = excluded.disc_no, duration_ms = excluded.duration_ms,
                    bitrate_kbps = excluded.bitrate_kbps,
                    sample_rate = excluded.sample_rate, channels = excluded.channels,
                    tagged = excluded.tagged, search_text = excluded.search_text,
                    missing = 0",
            )?;
            for track in tracks {
                let meta = &track.meta;
                statement.execute(params![
                    volume_id,
                    track.rel_path,
                    track.size,
                    track.mtime,
                    meta.codec,
                    meta.title,
                    meta.artist,
                    meta.album,
                    meta.album_artist,
                    meta.genre,
                    meta.year,
                    meta.track_no,
                    meta.disc_no,
                    meta.duration_ms,
                    meta.bitrate_kbps,
                    meta.sample_rate,
                    meta.channels,
                    meta.tagged,
                    search_text(track),
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_missing(&mut self, ids: &[i64]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut statement = tx.prepare("UPDATE tracks SET missing = 1 WHERE id = ?1")?;
            for id in ids {
                statement.execute([id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Finds tracks containing every word. Returns up to `limit` of them and the full count.
    pub fn search(&self, words: &[String], limit: usize) -> Result<(Vec<Track>, usize)> {
        let words: Vec<String> = words.iter().map(|word| word.to_lowercase()).collect();
        let filter: String = (1..=words.len())
            .map(|i| format!(" AND instr(t.search_text, ?{i}) > 0"))
            .collect();
        let mut statement = self.conn.prepare(&format!(
            "SELECT t.title, t.artist, t.album, t.codec, t.duration_ms, t.missing,
                    v.serial, t.rel_path, t.id, t.mtime_ms, t.added_at, t.liked_at, t.played_at,
                    t.album_artist
             FROM tracks t JOIN volumes v ON v.id = t.volume_id
             WHERE 1 {filter}
             ORDER BY t.artist IS NULL, t.artist COLLATE NOCASE, t.album COLLATE NOCASE,
                      t.disc_no, t.track_no, t.title COLLATE NOCASE"
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(&words))?;

        let mut tracks = Vec::new();
        let mut total = 0;
        while let Some(row) = rows.next()? {
            total += 1;
            if tracks.len() < limit {
                tracks.push(Track {
                    title: row.get(0)?,
                    artist: row.get(1)?,
                    album: row.get(2)?,
                    codec: row.get(3)?,
                    duration_ms: row.get(4)?,
                    missing: row.get(5)?,
                    volume: row.get(6)?,
                    rel_path: row.get(7)?,
                    id: row.get(8)?,
                    mtime: row.get(9)?,
                    added_at: row.get(10)?,
                    liked_at: row.get(11)?,
                    played_at: row.get(12)?,
                    album_artist: row.get(13)?,
                });
            }
        }
        Ok((tracks, total))
    }

    pub fn set_liked(&self, track: i64, liked: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE tracks SET liked_at = CASE WHEN ?2 THEN unixepoch() END WHERE id = ?1",
            params![track, liked],
        )?;
        Ok(())
    }

    pub fn mark_played(&self, track: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE tracks SET played_at = unixepoch(), play_count = play_count + 1 WHERE id = ?1",
            [track],
        )?;
        Ok(())
    }

    pub fn playlists(&self) -> Result<Vec<Playlist>> {
        let mut statement = self
            .conn
            .prepare("SELECT id, name FROM playlists ORDER BY id")?;
        let mut songs = self.conn.prepare(
            "SELECT track_id FROM playlist_tracks WHERE playlist_id = ?1 ORDER BY position, id",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.map(|row| {
            let (id, name) = row?;
            let tracks = songs.query_map([id], |row| row.get(0))?;
            Ok(Playlist {
                id,
                name,
                tracks: tracks.collect::<rusqlite::Result<_>>()?,
            })
        })
        .collect()
    }

    /// Returns the new playlist's ID.
    pub fn create_playlist(&self, name: &str) -> Result<i64> {
        self.conn
            .execute("INSERT INTO playlists (name) VALUES (?1)", [name])?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn rename_playlist(&self, id: i64, name: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE playlists SET name = ?2 WHERE id = ?1",
            params![id, name],
        )?;
        Ok(())
    }

    /// Only the list goes, its songs stay in the library.
    pub fn delete_playlist(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM playlists WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Returns false when the song was already in there.
    pub fn add_to_playlist(&self, playlist: i64, track: i64) -> Result<bool> {
        let end = self.playlist_end(playlist)?;
        self.place_in_playlist(playlist, track, end)
    }

    /// The position after a playlist's last song.
    pub fn playlist_end(&self, playlist: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT coalesce(max(position), 0) + 1 FROM playlist_tracks WHERE playlist_id = ?1",
            [playlist],
            |row| row.get(0),
        )?)
    }

    /// Adds a song at a position, so songs can arrive in any order. Does nothing if the playlist
    /// is gone by then.
    pub fn place_in_playlist(&self, playlist: i64, track: i64, position: i64) -> Result<bool> {
        let added = self.conn.execute(
            "INSERT OR IGNORE INTO playlist_tracks (playlist_id, track_id, position)
             SELECT id, ?2, ?3 FROM playlists WHERE id = ?1",
            [playlist, track, position],
        )?;
        Ok(added > 0)
    }

    pub fn track_at(&self, volume_id: i64, rel_path: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT id FROM tracks WHERE volume_id = ?1 AND rel_path = ?2",
            params![volume_id, rel_path],
            |row| row.get(0),
        )?)
    }

    /// Every measured song with the version of its file.
    pub fn levels(&self) -> Result<Vec<(i64, i64, Option<Level>)>> {
        let mut statement = self
            .conn
            .prepare("SELECT track_id, mtime_ms, loudness, peak, start_ms, end_ms FROM levels")?;
        let rows = statement.query_map([], |row| {
            let loudness: Option<f32> = row.get(2)?;
            let level = match loudness {
                Some(loudness) => Some(Level {
                    loudness,
                    peak: row.get(3)?,
                    start_ms: row.get(4)?,
                    end_ms: row.get(5)?,
                }),
                None => None,
            };
            Ok((row.get(0)?, row.get(1)?, level))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_level(&self, track: i64, mtime: i64, level: Option<Level>) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO levels (track_id, mtime_ms, loudness, peak, start_ms, end_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                track,
                mtime,
                level.map(|level| level.loudness),
                level.map(|level| level.peak),
                level.map(|level| level.start_ms),
                level.map(|level| level.end_ms),
            ],
        )?;
        Ok(())
    }

    /// The address of a song's cover. Empty if there is none, None if nobody looked yet.
    pub fn cover_link(&self, track: i64) -> Result<Option<String>> {
        let mut statement = self
            .conn
            .prepare("SELECT address FROM cover_links WHERE track_id = ?1")?;
        let mut rows = statement.query([track])?;
        Ok(rows.next()?.map(|row| row.get(0)).transpose()?)
    }

    pub fn save_cover_link(&self, track: i64, address: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO cover_links (track_id, address) VALUES (?1, ?2)",
            params![track, address],
        )?;
        Ok(())
    }

    pub fn remember_download(&self, source: &str, track: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO downloads (source, track_id) VALUES (?1, ?2)",
            params![source, track],
        )?;
        Ok(())
    }

    /// Its cover changed, so the address no longer fits.
    pub fn forget_cover_link(&self, track: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM cover_links WHERE track_id = ?1", [track])?;
        Ok(())
    }

    /// The upload a song was downloaded from.
    pub fn source_of(&self, track: i64) -> Result<Option<String>> {
        let mut statement = self
            .conn
            .prepare("SELECT source FROM downloads WHERE track_id = ?1")?;
        let mut rows = statement.query([track])?;
        Ok(rows.next()?.map(|row| row.get(0)).transpose()?)
    }

    /// Songs by the upload they came from, without those whose file is gone.
    pub fn downloads(&self) -> Result<HashMap<String, i64>> {
        let mut statement = self.conn.prepare(
            "SELECT d.source, d.track_id FROM downloads d JOIN tracks t ON t.id = d.track_id
             WHERE t.missing = 0",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Puts a playlist's songs in this order. Ones that aren't mentioned, because their drive is
    /// unplugged, keep their place.
    pub fn order_playlist(&self, playlist: i64, order: &[i64]) -> Result<()> {
        let mut statement = self.conn.prepare(
            "SELECT track_id, position FROM playlist_tracks WHERE playlist_id = ?1
             ORDER BY position, id",
        )?;
        let now = statement.query_map([playlist], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let now: Vec<(i64, i64)> = now.collect::<rusqlite::Result<_>>()?;
        let mut order = order.iter();
        let mentioned: HashSet<i64> = order.clone().copied().collect();
        // The positions stay the same and only change hands, as an import that is still going
        // on goes by them.
        let transaction = self.conn.unchecked_transaction()?;
        for (track, position) in now {
            let place = if mentioned.contains(&track) {
                order.next().copied()
            } else {
                None
            };
            transaction.execute(
                "UPDATE playlist_tracks SET position = ?3 WHERE playlist_id = ?1 AND track_id = ?2",
                [playlist, place.unwrap_or(track), position],
            )?;
        }
        Ok(transaction.commit()?)
    }

    pub fn remove_from_playlist(&self, playlist: i64, track: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
            [playlist, track],
        )?;
        Ok(())
    }

    /// Indexed folders, as volume serial and path on that volume.
    pub fn roots(&self) -> Result<Vec<(String, String)>> {
        let mut statement = self.conn.prepare(
            "SELECT v.serial, r.rel_path FROM roots r JOIN volumes v ON v.id = r.volume_id
             ORDER BY r.rel_path",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn stats(&self) -> Result<Stats> {
        let mut codecs = self.conn.prepare(
            "SELECT codec, count(*) FROM tracks WHERE missing = 0
             GROUP BY codec ORDER BY count(*) DESC",
        )?;
        let mut volumes = self.conn.prepare(
            "SELECT v.serial, v.label, count(t.id) FROM volumes v
             LEFT JOIN tracks t ON t.volume_id = v.id AND t.missing = 0
             GROUP BY v.id ORDER BY count(t.id) DESC",
        )?;
        let mut stats = self.conn.query_row(
            "SELECT count(*), count(DISTINCT artist),
                    (SELECT count(*) FROM (
                        SELECT DISTINCT coalesce(album_artist, artist), album FROM tracks
                        WHERE missing = 0 AND album IS NOT NULL)),
                    coalesce(sum(duration_ms), 0), coalesce(sum(size), 0),
                    coalesce(sum(NOT tagged), 0),
                    (SELECT count(*) FROM tracks WHERE missing = 1)
             FROM tracks WHERE missing = 0",
            [],
            |row| {
                Ok(Stats {
                    tracks: row.get(0)?,
                    artists: row.get(1)?,
                    albums: row.get(2)?,
                    duration_ms: row.get(3)?,
                    bytes: row.get(4)?,
                    untagged: row.get(5)?,
                    missing: row.get(6)?,
                    codecs: Vec::new(),
                    volumes: Vec::new(),
                })
            },
        )?;
        stats.codecs = codecs
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        stats.volumes = volumes
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(stats)
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version <= SCHEMA_VERSION,
        "this library was made by a newer version of rustify"
    );
    if version < 1 {
        tx.execute_batch(SCHEMA_V1)?;
    }
    if version < 2 {
        tx.execute_batch(SCHEMA_V2)?;
    }
    if version < 3 {
        tx.execute_batch(SCHEMA_V3)?;
    }
    if version < 4 {
        tx.execute_batch(SCHEMA_V4)?;
    }
    if version < 5 {
        tx.execute_batch(SCHEMA_V5)?;
    }
    if version < 6 {
        tx.execute_batch(SCHEMA_V6)?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

fn search_text(track: &NewTrack) -> String {
    let meta = &track.meta;
    let file_name = track.rel_path.rsplit('\\').next().unwrap_or_default();
    [
        Some(meta.title.as_str()),
        meta.artist.as_deref(),
        meta.album.as_deref(),
        meta.album_artist.as_deref(),
        Some(file_name),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n")
    .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlists_keep_order_and_leave_songs_alone() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let mut library = Library::open(&folder.path().join("test.db"))?;
        let volume = library.upsert_volume("AA", "")?;
        let songs: Vec<_> = ["a", "b", "c"]
            .iter()
            .map(|name| NewTrack {
                rel_path: format!("{name}.mp3"),
                size: 1,
                mtime: 1,
                meta: Metadata::default(),
            })
            .collect();
        library.save_tracks(volume, &songs)?;

        let mix = library.create_playlist("mix")?;
        for track in [3, 1, 2] {
            assert!(library.add_to_playlist(mix, track)?);
        }
        assert!(!library.add_to_playlist(mix, 1)?);
        library.remove_from_playlist(mix, 1)?;
        library.rename_playlist(mix, "better mix")?;
        let expected = Playlist {
            id: mix,
            name: "better mix".into(),
            tracks: vec![3, 2],
        };
        assert_eq!(library.playlists()?, [expected]);

        // Downloads can finish in any order.
        let later = library.create_playlist("later")?;
        for (track, position) in [(2, 3), (1, 1), (3, 2)] {
            assert!(library.place_in_playlist(later, track, position)?);
        }
        library.remove_from_playlist(later, 1)?;
        library.add_to_playlist(later, 1)?;
        assert_eq!(library.playlists()?[1].tracks, [3, 2, 1]);
        library.order_playlist(later, &[1, 3, 2])?;
        assert_eq!(library.playlists()?[1].tracks, [1, 3, 2]);
        // The third is on a drive that isn't there.
        library.order_playlist(later, &[3, 1])?;
        assert_eq!(library.playlists()?[1].tracks, [3, 1, 2]);
        library.delete_playlist(later)?;
        assert!(!library.place_in_playlist(later, 1, 1)?);

        library.remember_download("YouTube:x", 2)?;
        assert_eq!(library.downloads()?.get("YouTube:x"), Some(&2));
        library.mark_missing(&[2])?;
        assert!(library.downloads()?.is_empty());

        library.delete_playlist(mix)?;
        assert!(library.playlists()?.is_empty());
        assert_eq!(library.stats()?.tracks, 2);
        Ok(())
    }
}
