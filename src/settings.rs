//! What the user chose, kept in `settings.toml`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::discord::Line;
use crate::equalizer::{Bands, FLAT};
use crate::player::{Mix, Repeat};
use crate::theme::Look;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Background {
    #[default]
    Song,
    Theme,
    Picture,
}

/// What the sidebar lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    #[default]
    Playlists,
    Artists,
    Albums,
}

/// The order of a list of songs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
    /// The list's own, such as the order songs were added to a playlist.
    #[default]
    Own,
    Title,
    Artist,
    Newest,
    Length,
}

/// How loud songs are made when they are all played equally loud.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Loudness {
    Quiet,
    #[default]
    Normal,
    Loud,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sound {
    /// Plays every song equally loud.
    pub even: bool,
    pub loudness: Loudness,
    /// Seconds one song fades into the next.
    pub crossfade: u8,
    /// Doesn't fade between songs of an album that plays in order.
    pub keep_albums: bool,
    pub equalizer: bool,
    pub bands: Bands,
    /// The user's own presets.
    pub presets: BTreeMap<String, Bands>,
    /// Lists with a sound of their own, such as `playlist:3`.
    pub lists: BTreeMap<String, Bands>,
}

impl Default for Sound {
    fn default() -> Self {
        Self {
            even: true,
            loudness: Loudness::Normal,
            crossfade: 0,
            keep_albums: true,
            equalizer: false,
            bands: FLAT,
            presets: BTreeMap::new(),
            lists: BTreeMap::new(),
        }
    }
}

impl Sound {
    pub const LONGEST_CROSSFADE: u8 = 12;

    pub fn mix(&self) -> Mix {
        let loudness = match self.loudness {
            Loudness::Quiet => -19.0,
            Loudness::Normal => -14.0,
            Loudness::Loud => -11.0,
        };
        let seconds = self.crossfade.min(Self::LONGEST_CROSSFADE);
        Mix {
            crossfade: Duration::from_secs(seconds as u64),
            keep_albums: self.keep_albums,
            loudness: self.even.then_some(loudness),
        }
    }
}

/// The song on the user's Discord profile.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OnDiscord {
    pub on: bool,
    pub line: Line,
    /// Shows that something is playing, but not what.
    pub hide_song: bool,
    /// Stays there while the music is paused.
    pub keep_paused: bool,
}

impl Default for OnDiscord {
    fn default() -> Self {
        Self {
            on: false,
            line: Line::Song,
            hide_song: false,
            keep_paused: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// A built-in theme's ID or a file name in the themes folder.
    pub theme: String,
    pub background: Background,
    pub picture: Option<PathBuf>,
    pub visualizer: bool,
    pub animations: bool,
    pub close_to_tray: bool,
    /// Look for missing covers on the internet.
    pub find_covers: bool,
    /// Look for lyrics on the internet.
    pub find_lyrics: bool,
    /// Work out the times of lyrics that have none, once what it takes was downloaded.
    pub sync_lyrics: bool,
    pub find_updates: bool,
    pub volume: u8,
    pub shuffled: bool,
    pub repeat: Repeat,
    pub sidebar_open: bool,
    pub sidebar_width: f32,
    pub side: Side,
    pub last_track: Option<i64>,
    /// Whether the cover screen's background drifts.
    pub stage_motion: bool,
    pub look: Look,
    pub sound: Sound,
    pub discord: OnDiscord,
    /// Lists that aren't in their own order.
    pub sorts: BTreeMap<String, Sort>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "crystal".into(),
            background: Background::Song,
            picture: None,
            visualizer: true,
            animations: true,
            close_to_tray: false,
            find_covers: true,
            find_lyrics: true,
            sync_lyrics: true,
            find_updates: true,
            volume: 60,
            shuffled: false,
            repeat: Repeat::Off,
            sidebar_open: true,
            sidebar_width: 262.0,
            side: Side::Playlists,
            last_track: None,
            stage_motion: true,
            look: Look::default(),
            sound: Sound::default(),
            discord: OnDiscord::default(),
            sorts: BTreeMap::new(),
        }
    }
}

impl Settings {
    /// Falls back to the defaults when the file is missing or damaged.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Goes through a temporary file, so a crash can't leave half of one behind.
    pub fn save(&self, path: &Path) -> Result<()> {
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, toml::to_string_pretty(self)?)?;
        Ok(std::fs::rename(temporary, path)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_what_it_saved_and_tolerates_damage() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("settings.toml");
        assert_eq!(Settings::load(&path), Settings::default());

        let settings = Settings {
            volume: 12,
            repeat: Repeat::One,
            picture: Some("D:\\a.png".into()),
            sorts: [("album:a\u{1f}b".to_string(), Sort::Title)].into(),
            sound: Sound {
                crossfade: 5,
                presets: [("Mine".to_string(), [1.5; 10])].into(),
                lists: [("playlist:3".to_string(), FLAT)].into(),
                ..Sound::default()
            },
            ..Settings::default()
        };
        settings.save(&path)?;
        assert_eq!(Settings::load(&path), settings);

        // Settings added later fall back to their defaults.
        std::fs::write(&path, "volume = 5")?;
        assert_eq!(Settings::load(&path).volume, 5);
        std::fs::write(&path, "volume = [")?;
        assert_eq!(Settings::load(&path), Settings::default());
        Ok(())
    }
}
