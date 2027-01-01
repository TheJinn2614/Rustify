//! What the user chose, kept in `settings.toml`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::player::Repeat;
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
