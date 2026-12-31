mod db;
mod decoder;
mod memory;
mod output;
mod player;
mod queue;
mod scanner;
mod tags;
mod terminal;
mod volume;

use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use db::{Library, Track};

#[derive(Parser)]
#[command(name = "rustify", version, about = "Lightweight local music player")]
struct Cli {
    /// Library file to use instead of %LOCALAPPDATA%\Rustify\library.db
    #[arg(long, global = true, value_name = "FILE")]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Index a music folder, or pick up changes in one already indexed
    Scan { folder: PathBuf },
    /// List tracks, optionally filtered by title, artist, album or file name
    List {
        query: Vec<String>,
        #[arg(short, long, default_value_t = 50)]
        limit: usize,
    },
    /// Play everything, or only the tracks matching a search
    Play {
        query: Vec<String>,
        #[arg(short, long)]
        shuffle: bool,
        /// Starting volume, from 0 to 100
        #[arg(short, long, default_value_t = 80, value_parser = clap::value_parser!(u8).range(..=100))]
        volume: u8,
    },
    /// Show a summary of the library
    Stats,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let db_path = match cli.db {
        Some(path) => path,
        None => default_db_path()?,
    };
    let mut library = Library::open(&db_path)
        .with_context(|| format!("could not open library {}", db_path.display()))?;

    match cli.command {
        Command::Scan { folder } => scan(&mut library, &folder),
        Command::List { query, limit } => list(&library, &query, limit),
        Command::Play {
            query,
            shuffle,
            volume,
        } => {
            let (mut tracks, _) = library.search(&query, usize::MAX)?;
            tracks.retain(|track| !track.missing);
            anyhow::ensure!(!tracks.is_empty(), "no tracks found");
            // Playback doesn't need the database, so free its memory.
            drop(library);
            terminal::play(tracks, shuffle, volume)
        }
        Command::Stats => stats(&library),
    }
}

fn default_db_path() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
    Ok(PathBuf::from(base).join("Rustify").join("library.db"))
}

fn scan(library: &mut Library, folder: &std::path::Path) -> Result<()> {
    let started = std::time::Instant::now();
    let show_progress = std::io::stderr().is_terminal();
    let report = scanner::scan(library, folder, |seen| {
        if show_progress && seen % 250 == 0 {
            eprint!("\r{seen} files checked...");
        }
    })?;
    if show_progress {
        eprint!("\r                              \r");
    }

    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    println!(
        "{} added, {} updated, {} unchanged, {} missing ({:.1}s)",
        report.added,
        report.updated,
        report.unchanged,
        report.missing,
        started.elapsed().as_secs_f32()
    );
    if report.incomplete {
        println!("Some files or folders could not be read, so no tracks were marked missing.");
    }
    Ok(())
}

fn list(library: &Library, query: &[String], limit: usize) -> Result<()> {
    let online = volume::online();
    let (tracks, total) = library.search(query, limit)?;

    for track in &tracks {
        println!("{}", describe(track, online.contains_key(&track.volume)));
    }
    if tracks.len() < total {
        println!(
            "... showing {} of {total}, use --limit to see more",
            tracks.len()
        );
    } else {
        println!("{}", count(total));
    }
    Ok(())
}

fn describe(track: &Track, online: bool) -> String {
    let artist = track.artist.as_deref().unwrap_or("Unknown artist");
    let mut line = format!("{artist} - {}", track.title);
    // Singles usually have an album named after the song.
    if let Some(album) = track.album.as_ref().filter(|album| **album != track.title) {
        line.push_str(&format!(" ({album})"));
    }
    let length = track.duration_ms.map_or("?:??".into(), clock);
    line.push_str(&format!("  [{length} {}]", track.codec));
    if track.missing {
        line.push_str("  MISSING");
    } else if !online {
        line.push_str("  OFFLINE");
    }
    line
}

fn stats(library: &Library) -> Result<()> {
    let stats = library.stats()?;
    println!("Tracks    {}", stats.tracks);
    println!("Artists   {}", stats.artists);
    println!("Albums    {}", stats.albums);
    println!("Length    {}", clock(stats.duration_ms));
    println!("Size      {:.2} GB", stats.bytes as f64 / 1e9);
    println!("Untagged  {}", stats.untagged);
    println!("Missing   {}", stats.missing);

    println!("\nFormats");
    for (codec, count) in &stats.codecs {
        println!("  {codec:<8}{count}");
    }

    let online = volume::online();
    println!("\nDrives");
    for (serial, label, count) in &stats.volumes {
        let state = match online.get(serial) {
            Some(mount) => format!("online at {}", volume::display(mount)),
            None => "offline".into(),
        };
        let label = if label.is_empty() { "(no name)" } else { label };
        println!("  {label} [{serial}]  {count} tracks, {state}");
    }
    Ok(())
}

fn count(tracks: usize) -> String {
    format!("{tracks} {}", if tracks == 1 { "track" } else { "tracks" })
}

/// Formats milliseconds as m:ss, or h:mm:ss from one hour up.
fn clock(ms: i64) -> String {
    let s = ms / 1000;
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", s / 60 % 60, s % 60),
    }
}
