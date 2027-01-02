//! Everything behind both the app and the command line.

pub mod app;
pub mod backdrop;
pub mod covers;
pub mod db;
pub mod deck;
pub mod decoder;
pub mod discord;
pub mod download;
pub mod equalizer;
pub mod genius;
pub mod hear;
pub mod import;
pub mod install;
pub mod loudness;
pub mod lyrics;
pub mod media;
pub mod memory;
pub mod online;
pub mod output;
pub mod player;
pub mod queue;
pub mod remux;
pub mod resample;
pub mod scanner;
pub mod settings;
pub mod stage;
pub mod sync;
pub mod tags;
pub mod terminal;
pub mod theme;
pub mod tools;
pub mod update;
pub mod volume;
pub mod window;
pub mod ytdlp;

use std::path::PathBuf;

use anyhow::{Context, Result};

/// Where the library, settings, themes and covers live.
pub fn data_dir() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
    Ok(PathBuf::from(base).join("Rustify"))
}

pub fn count(tracks: usize) -> String {
    format!("{tracks} {}", if tracks == 1 { "track" } else { "tracks" })
}

/// Formats milliseconds as m:ss, or h:mm:ss from one hour up.
pub fn clock(ms: i64) -> String {
    let s = ms / 1000;
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", s / 60 % 60, s % 60),
    }
}
