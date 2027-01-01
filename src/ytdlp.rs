//! Searches SoundCloud and YouTube through yt-dlp, if it is installed.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

const TIME_LIMIT: Duration = Duration::from_secs(60);
const PROGRAM: &str = if cfg!(windows) {
    "yt-dlp.exe"
} else {
    "yt-dlp"
};

/// One search result.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Hit {
    #[serde(default)]
    pub title: String,
    /// Who posted it, which often isn't who made it.
    pub uploader: Option<String>,
    pub channel: Option<String>,
    /// In seconds.
    pub duration: Option<f64>,
    #[serde(default)]
    thumbnails: Vec<Thumbnail>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Thumbnail {
    url: String,
    width: Option<f64>,
}

impl Hit {
    /// The best picture that is a good size for a cover.
    pub fn picture(&self) -> Option<&str> {
        let square = self.thumbnails.iter().find(|t| t.url.contains("t500x500"));
        let widest = || {
            let wide = |t: &&Thumbnail| t.width.unwrap_or(0.0) as i64;
            self.thumbnails.iter().max_by_key(wide)
        };
        let picture = &square.or_else(widest)?.url;
        // SoundCloud shows the uploader's own face when a song has no artwork.
        (!picture.contains("/avatars-")).then_some(picture)
    }
}

/// Where yt-dlp is, looked up every time so installing it takes effect right away.
pub fn program() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    // A running app doesn't notice that winget changed the PATH.
    let links = std::env::var_os("LOCALAPPDATA")
        .map(|base| PathBuf::from(base).join(r"Microsoft\WinGet\Links"));
    std::env::split_paths(&path)
        .chain(links)
        .map(|folder| folder.join(PROGRAM))
        .find(|program| program.is_file())
}

/// SoundCloud results first, then YouTube's.
pub fn search(query: &str) -> Result<Vec<Hit>> {
    let program = program().context("yt-dlp is not installed")?;
    let mut command = Command::new(program);
    command
        .args(["--ignore-config", "--no-warnings", "--ignore-errors"])
        .args(["--flat-playlist", "--dump-json", "--"])
        .arg(format!("scsearch8:{query}"))
        .arg(format!("ytsearch6:{query}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    quietly(&mut command);

    let mut child = command.spawn()?;
    let mut output = child.stdout.take().context("yt-dlp has no output")?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        output.read_to_string(&mut text).map(|_| text)
    });
    let deadline = Instant::now() + TIME_LIMIT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("yt-dlp took too long");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = reader.join().unwrap_or_else(|_| Ok(String::new()))?;
    let hits = parse(&text);
    // One of the two sites being down is fine as long as the other answered.
    if hits.is_empty() && !status.success() {
        bail!("yt-dlp could not search");
    }
    Ok(hits)
}

fn parse(text: &str) -> Vec<Hit> {
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// No console window, and games and the music itself go first.
#[cfg(windows)]
fn quietly(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    use windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};
    command.creation_flags((CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS).0);
}

#[cfg(not(windows))]
fn quietly(_: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_results_and_picks_pictures() {
        let text = r#"{"title":"wifiskeleton - angel","uploader":"reposts","duration":62.1,"thumbnails":[{"id":"large","url":"https://i1.sndcdn.com/artworks-1-large.jpg","width":100},{"id":"t500x500","url":"https://i1.sndcdn.com/artworks-1-t500x500.jpg","width":500},{"id":"original","url":"https://i1.sndcdn.com/artworks-1-original.jpg","preference":10}]}
not json
{"title":"angel","uploader":"someone","duration":null,"thumbnails":[{"url":"https://i1.sndcdn.com/avatars-9-t500x500.jpg"}]}
{"title":"angel","channel":"tube","thumbnails":[{"url":"small","width":360},{"url":"big","width":720}]}"#;
        let hits = parse(text);
        let pictures: Vec<_> = hits.iter().map(Hit::picture).collect();
        let first = "https://i1.sndcdn.com/artworks-1-t500x500.jpg";
        assert_eq!(pictures, [Some(first), None, Some("big")]);
    }
}
