//! Searches SoundCloud and YouTube and downloads from them, through yt-dlp.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::online::{lead, letters};
use crate::tools;

/// Reasons for failing that others look for.
pub const PREVIEW: &str = "only a preview of it is available";
pub const TOO_MANY: &str = "too many requests, try again in a while";

/// Longest wait for the next sign of life.
const PATIENCE: Duration = Duration::from_secs(60);
/// Most songs taken from one link, since a channel can have thousands.
const MOST: usize = 500;

/// One song on SoundCloud or YouTube.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Hit {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    /// Who posted it, which often isn't who made it.
    pub uploader: Option<String>,
    pub channel: Option<String>,
    /// In seconds.
    pub duration: Option<f64>,
    #[serde(default)]
    thumbnails: Vec<Thumbnail>,
    webpage_url: Option<String>,
    url: Option<String>,
    artist: Option<String>,
    artists: Option<Vec<String>>,
    track: Option<String>,
    pub album: Option<String>,
    pub playlist_title: Option<String>,
    /// For search results, what was searched for.
    playlist_id: Option<String>,
    formats: Option<Vec<Format>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Thumbnail {
    url: String,
    width: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Format {
    format_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Site {
    SoundCloud,
    YouTube,
}

impl Site {
    pub fn name(self) -> &'static str {
        match self {
            Self::SoundCloud => "SoundCloud",
            Self::YouTube => "YouTube",
        }
    }

    /// Which site a link leads to, by its host and nothing else.
    fn of(link: &str) -> Option<Self> {
        let host = host(link)?;
        let is = |domain: &str| {
            host.strip_suffix(domain)
                .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
        };
        if is("soundcloud.com") {
            Some(Self::SoundCloud)
        } else if is("youtube.com") || is("youtu.be") {
            Some(Self::YouTube)
        } else {
            None
        }
    }
}

fn host(link: &str) -> Option<String> {
    let rest = link
        .strip_prefix("https://")
        .or_else(|| link.strip_prefix("http://"))?;
    let host = rest.split(['/', '?', '#']).next()?;
    // What comes before an @ is a login, which can be dressed up as a host.
    let clean = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '-';
    (!host.is_empty() && host.chars().all(clean)).then(|| host.to_lowercase())
}

/// What someone typed or pasted into the search box.
#[derive(Clone, Debug, PartialEq)]
pub enum Query {
    Words(String),
    Link(Site, String),
    Spotify,
    /// A link to somewhere else.
    Unknown,
}

impl Query {
    pub fn read(text: &str) -> Self {
        let text = text.trim();
        let link = match text.split_once("://") {
            _ if text.contains(char::is_whitespace) => None,
            Some(("http" | "https", _)) => Some(text.to_string()),
            // Copied without the front.
            None if ["soundcloud.com/", "youtube.com/", "youtu.be/"]
                .iter()
                .any(|start| text.trim_start_matches("www.").starts_with(start)) =>
            {
                Some(format!("https://{text}"))
            }
            _ => None,
        };
        let Some(link) = link else {
            return Self::Words(text.into());
        };
        if let Some(site) = Site::of(&link) {
            return Self::Link(site, link);
        }
        let spotify = host(&link).is_some_and(|host| {
            host == "spotify.link" || host == "spotify.com" || host.ends_with(".spotify.com")
        });
        if spotify {
            Self::Spotify
        } else {
            Self::Unknown
        }
    }
}

impl Hit {
    pub fn link(&self) -> Option<&str> {
        let links = [self.webpage_url.as_deref(), self.url.as_deref()];
        let mut links = links.into_iter().flatten();
        links.find(|link| Site::of(link).is_some())
    }

    pub fn site(&self) -> Option<Site> {
        Site::of(self.link()?)
    }

    /// Names the upload itself, so it is known again whatever its title says.
    pub fn source(&self) -> Option<String> {
        (!self.id.is_empty()).then_some(())?;
        Some(format!("{}:{}", self.site()?.name(), self.id))
    }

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

    /// The smallest picture that is still sharp in a list.
    pub fn small_picture(&self) -> Option<&str> {
        let enough = self.thumbnails.iter().filter(|t| t.width >= Some(100.0));
        let smallest = enough.min_by_key(|t| t.width.unwrap_or(0.0) as i64);
        Some(&smallest.or(self.thumbnails.last())?.url)
    }

    /// Whether SoundCloud gives out nothing but the first half minute. Only known for songs that
    /// were looked at one by one.
    pub fn only_preview(&self) -> bool {
        self.formats.as_ref().is_some_and(|formats| {
            let is_preview = |f: &Format| {
                let id = f.format_id.as_deref();
                id.is_some_and(|id| id.ends_with("_preview"))
            };
            !formats.is_empty() && formats.iter().all(is_preview)
        })
    }

    /// Works out the title and artist. Uploads rarely say which is which.
    pub fn names(&self) -> (String, String) {
        let by = self.uploader.as_deref().or(self.channel.as_deref());
        let by = by.unwrap_or("Unknown artist").trim();
        let credited = match &self.artists {
            Some(artists) if !artists.is_empty() => Some(artists.join(", ")),
            _ => self.artist.clone(),
        };
        let credited = credited.filter(|name| !name.trim().is_empty());
        if let (Some(track), Some(artist)) = (&self.track, &credited) {
            return (track.trim().into(), artist.trim().into());
        }
        let title = without_noise(&self.title);
        // YouTube's own channels for artists.
        if let Some(artist) = by.strip_suffix(" - Topic") {
            return (title, artist.into());
        }
        let split = [" - ", " – ", " — "]
            .iter()
            .find_map(|dash| title.split_once(dash))
            .map(|(left, right)| (left.trim(), right.trim()))
            .filter(|(left, right)| !left.is_empty() && !right.is_empty());
        let Some((left, right)) = split else {
            return (title, credited.unwrap_or_else(|| by.into()));
        };
        let same = |a: &str, b: &str| !letters(a).is_empty() && letters(a) == letters(b);
        let artist = credited.as_deref().unwrap_or(by);
        if same(left, artist) || same(lead(left), artist) {
            (right.into(), left.into())
        } else if same(right, artist) {
            (left.into(), right.into())
        } else if credited.is_some() || is_version(right) {
            (title.clone(), artist.into())
        } else {
            (right.into(), left.into())
        }
    }
}

/// "angel - slowed" is a version of a song and not one by "angel".
fn is_version(text: &str) -> bool {
    const WORDS: [&str; 16] = [
        "slowed",
        "sped",
        "speed",
        "up",
        "nightcore",
        "remix",
        "live",
        "acoustic",
        "demo",
        "instrumental",
        "reverb",
        "cover",
        "remaster",
        "remastered",
        "unreleased",
        "snippet",
    ];
    let text = text.to_lowercase();
    let mut words = text.split(|c: char| !c.is_alphanumeric());
    text.starts_with("live at ") || words.all(|word| word.is_empty() || WORDS.contains(&word))
}

/// Takes "(Official Video)" and the like out, but keeps "(feat. Someone)".
pub fn without_noise(title: &str) -> String {
    const NOISE: [&str; 20] = [
        "official",
        "music",
        "video",
        "audio",
        "lyric",
        "lyrics",
        "visualizer",
        "visualiser",
        "hd",
        "hq",
        "4k",
        "mv",
        "1080p",
        "720p",
        "with",
        "clip",
        "full",
        "version",
        "free",
        "download",
    ];
    let mut kept = String::new();
    let mut rest = title;
    while let Some(start) = rest.find(['(', '[']) {
        let close = if rest[start..].starts_with('(') {
            ')'
        } else {
            ']'
        };
        let Some(end) = rest[start..].find(close).map(|end| start + end) else {
            break;
        };
        let inside = rest[start + 1..end].to_lowercase();
        let mut words = inside.split(|c: char| !c.is_alphanumeric()).peekable();
        words.next_if(|word| word.is_empty());
        let noise =
            words.peek().is_some() && words.all(|word| word.is_empty() || NOISE.contains(&word));
        kept.push_str(&rest[..start]);
        if !noise {
            kept.push_str(&rest[start..=end]);
        }
        rest = &rest[end + 1..];
    }
    kept.push_str(rest);
    let tidy = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    if tidy.is_empty() {
        title.trim().into()
    } else {
        tidy
    }
}

/// SoundCloud results first, then YouTube's. For matching covers.
pub fn search(query: &str) -> Result<Vec<Hit>> {
    let program = tools::ytdlp().context("yt-dlp is not installed")?;
    let mut hits = Vec::new();
    find(&program, query, (8, 6), &AtomicBool::new(false), |hit| {
        hits.push(hit)
    })?;
    Ok(hits)
}

/// The picture of one upload, given as its source, such as "SoundCloud:123".
pub fn picture_of(source: &str) -> Result<Option<String>> {
    let link = match source.split_once(':') {
        Some(("SoundCloud", id)) => format!("https://api.soundcloud.com/tracks/{id}"),
        Some(("YouTube", id)) => {
            return Ok(Some(format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg")))
        }
        _ => return Ok(None),
    };
    let mut command = Command::new(tools::ytdlp().context("yt-dlp is not installed")?);
    command
        .args(["--ignore-config", "--no-warnings", "--no-playlist"])
        .args(["--ignore-no-formats-error", "--dump-json", "--"])
        .arg(link);
    let mut picture = None;
    run(command, &AtomicBool::new(false), |line| {
        let hit = serde_json::from_str::<Hit>(line).ok();
        picture = hit.and_then(|hit| hit.picture().map(Into::into));
    })?;
    Ok(picture)
}

/// Searches both sites, handing over results as they come.
pub fn search_each(query: &str, stop: &AtomicBool, each: impl FnMut(Hit)) -> Result<()> {
    find(&tools::get_ytdlp()?, query, (12, 10), stop, each)
}

fn find(
    program: &Path,
    query: &str,
    (soundcloud, youtube): (u8, u8),
    stop: &AtomicBool,
    mut each: impl FnMut(Hit),
) -> Result<()> {
    let mut command = Command::new(program);
    command
        .args(["--ignore-config", "--no-warnings", "--ignore-errors"])
        .args(["--flat-playlist", "--dump-json", "--"])
        .arg(format!("scsearch{soundcloud}:{query}"))
        .arg(format!("ytsearch{youtube}:{query}"));
    let mut any = false;
    let result = run(command, stop, |line| {
        if let Ok(hit) = serde_json::from_str(line) {
            any = true;
            each(hit);
        }
    });
    // One of the two sites being down is fine as long as the other answered.
    if any {
        Ok(())
    } else {
        result
    }
}

/// Runs several searches on one site in one go. Each comes with how many results to get, and
/// each result with the search it belongs to.
pub fn search_many(
    site: Site,
    queries: &[(String, usize)],
    stop: &AtomicBool,
    mut each: impl FnMut(String, Hit),
) -> Result<()> {
    let mut command = Command::new(tools::get_ytdlp()?);
    command
        .args(["--ignore-config", "--no-warnings", "--ignore-errors"])
        .args(["--flat-playlist", "--dump-json", "--"]);
    let kind = match site {
        Site::SoundCloud => "scsearch",
        Site::YouTube => "ytsearch",
    };
    for (query, most) in queries {
        command.arg(format!("{kind}{most}:{query}"));
    }
    let mut any = false;
    let result = run(command, stop, |line| {
        if let Ok(hit) = serde_json::from_str::<Hit>(line) {
            any = true;
            if let Some(query) = hit.playlist_id.clone() {
                each(query, hit);
            }
        }
    });
    if any {
        Ok(())
    } else {
        result
    }
}

/// Lists the songs behind a link, handing them over as they come.
pub fn list(site: Site, link: &str, stop: &AtomicBool, mut each: impl FnMut(Hit)) -> Result<()> {
    let mut command = Command::new(tools::get_ytdlp()?);
    command.args(["--ignore-config", "--no-warnings", "--ignore-errors"]);
    command.args(["--ignore-no-formats-error", "--lazy-playlist"]);
    match site {
        // Its playlists come without titles, so every song has to be looked at.
        Site::SoundCloud => &mut command,
        Site::YouTube => command.arg("--flat-playlist"),
    };
    // A link to one song of a playlist means that song.
    command.args(["--no-playlist", "--playlist-items"]);
    command.arg(format!("1:{MOST}"));
    command.args(["--dump-json", "--", link]);

    let mut any = false;
    let result = run(command, stop, |line| {
        let Ok(hit) = serde_json::from_str::<Hit>(line) else {
            return;
        };
        let gone = matches!(hit.title.as_str(), "[Private video]" | "[Deleted video]");
        if !gone && !hit.title.is_empty() && hit.link().is_some() {
            any = true;
            each(hit);
        }
    });
    match result {
        // Some songs of a list being gone is no reason to lose the rest.
        Err(_) if any => Ok(()),
        Ok(()) if !any => bail!("no songs behind that link"),
        other => other,
    }
}

/// Downloads a song's best audio into an empty folder, as it is. `progress` gets 0 to 1.
pub fn download(
    link: &str,
    folder: &Path,
    stop: &AtomicBool,
    mut progress: impl FnMut(f32),
) -> Result<(PathBuf, Hit)> {
    let site = Site::of(link).context("not a SoundCloud or YouTube link")?;
    let mut command = Command::new(tools::get_ytdlp()?);
    command.args(["--ignore-config", "--no-warnings", "--no-playlist"]);
    command.args(["--newline", "--progress", "--no-simulate", "--no-mtime"]);
    // Anything FFmpeg would fix is done by us.
    command.args(["--fixup", "never", "--no-part", "--retries", "3"]);
    let whole = "[format_id!$=_preview][ext!=aiff][ext!=aif]";
    command.arg("-f");
    command.arg(format!("ba{whole}/b{whole}"));
    command.args(["--print", "before_dl:INFO %()j"]);
    command.args([
        "--progress-template",
        "download:AT %(progress.downloaded_bytes)s %(progress.total_bytes)s \
         %(progress.total_bytes_estimate)s %(progress.fragment_index)s %(progress.fragment_count)s",
    ]);
    if site == Site::YouTube {
        // Without it some songs still work, so this isn't fatal.
        if let Ok(deno) = tools::get_deno() {
            let mut runtime = std::ffi::OsString::from("deno:");
            runtime.push(deno);
            command.arg("--js-runtimes").arg(runtime);
        }
    }
    command.arg("-o").arg(folder.join("audio.%(ext)s"));
    command.arg("--").arg(link);

    let mut hit = None;
    run(command, stop, |line| {
        if let Some(info) = line.strip_prefix("INFO ") {
            hit = serde_json::from_str(info).ok();
        } else if let Some(done) = line.strip_prefix("AT ").and_then(fraction) {
            progress(done);
        }
    })?;

    let files = std::fs::read_dir(folder)?.filter_map(|entry| Some(entry.ok()?.path()));
    let is_audio = |path: &PathBuf| path.file_stem().is_some_and(|stem| stem == "audio");
    let file = files.into_iter().find(is_audio);
    Ok((
        file.context("yt-dlp saved nothing")?,
        hit.context("yt-dlp said nothing about the song")?,
    ))
}

/// Reads "downloaded total estimate fragment fragments", where unknown ones are "NA".
fn fraction(line: &str) -> Option<f32> {
    let numbers: Vec<Option<f32>> = line.split(' ').map(|n| n.trim().parse().ok()).collect();
    let [done, total, estimate, fragment, fragments] = numbers[..] else {
        return None;
    };
    let part = match (fragment, fragments) {
        (Some(at), Some(of)) if of > 0.0 => at / of,
        _ => done? / total.or(estimate).filter(|&total| total > 0.0)?,
    };
    Some(part.clamp(0.0, 1.0))
}

/// Runs yt-dlp, handing over each line it prints. Fails with its own words if it does.
fn run(mut command: Command, stop: &AtomicBool, mut each: impl FnMut(&str)) -> Result<()> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PYTHONIOENCODING", "utf-8");
    quietly(&mut command);
    let mut child = Running::start(&mut command)?;
    let output = child.child.stdout.take().context("yt-dlp has no output")?;
    let mut errors = child.child.stderr.take().context("yt-dlp has no output")?;
    let errors = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = errors.read_to_end(&mut text);
        String::from_utf8_lossy(&text).into_owned()
    });
    let (sender, lines) = channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(output);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            let text = String::from_utf8_lossy(&line).trim_end().to_string();
            if sender.send(text).is_err() {
                return;
            }
            line.clear();
        }
    });

    let mut alive = Instant::now();
    loop {
        match lines.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                alive = Instant::now();
                each(&line);
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        ensure!(!stop.load(Ordering::Relaxed), "stopped");
        ensure!(
            alive.elapsed() < PATIENCE,
            "the site took too long to answer"
        );
    }
    let status = child.child.wait()?;
    if status.success() {
        return Ok(());
    }
    bail!(explain(&errors.join().unwrap_or_default()))
}

/// Puts yt-dlp's reasons in plain words.
fn explain(errors: &str) -> String {
    let lower = errors.to_lowercase();
    let known = [
        ("requested format is not available", PREVIEW),
        ("drm", "it is copy-protected"),
        ("private video", "it is private"),
        (
            "sign in to confirm your age",
            "YouTube wants proof of age for it",
        ),
        (
            "sign in to confirm",
            "YouTube is asking for a sign-in, try again later",
        ),
        ("in your country", "it is not available in your country"),
        ("geo restriction", "it is not available in your country"),
        ("http error 429", TOO_MANY),
        ("http error 404", "it is gone"),
        ("video unavailable", "it is gone"),
        ("getaddrinfo", "no internet connection"),
        ("failed to resolve", "no internet connection"),
        ("timed out", "the site took too long to answer"),
    ];
    if let Some((_, reason)) = known.iter().find(|(sign, _)| lower.contains(sign)) {
        return reason.to_string();
    }
    let line = errors.lines().find_map(|line| line.strip_prefix("ERROR: "));
    let line = line.unwrap_or("yt-dlp failed");
    line.chars().take(140).collect()
}

/// A child process that ends, along with everything it started, when this is dropped.
pub struct Running {
    pub child: Child,
    #[cfg(windows)]
    _job: Option<windows::core::Owned<windows::Win32::Foundation::HANDLE>>,
}

impl Running {
    #[cfg(windows)]
    pub fn start(command: &mut Command) -> Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::*;
        let child = command.spawn()?;
        // yt-dlp.exe unpacks itself and runs as a second process, which killing the first would
        // leave behind.
        let job = unsafe {
            CreateJobObjectW(None, None).ok().and_then(|job| {
                let job = windows::core::Owned::new(job);
                let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                SetInformationJobObject(
                    *job,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of_val(&limits) as u32,
                )
                .ok()?;
                AssignProcessToJobObject(*job, HANDLE(child.as_raw_handle())).ok()?;
                Some(job)
            })
        };
        Ok(Self { child, _job: job })
    }

    #[cfg(not(windows))]
    pub fn start(command: &mut Command) -> Result<Self> {
        Ok(Self {
            child: command.spawn()?,
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// No console window, and games and the music itself go first.
#[cfg(windows)]
pub fn quietly(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    use windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};
    command.creation_flags((CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS).0);
}

#[cfg(not(windows))]
pub fn quietly(_: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<Hit> {
        let lines = text.lines();
        lines.filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    #[test]
    fn reads_results_and_picks_pictures() {
        let text = r#"{"title":"wifiskeleton - angel","uploader":"reposts","duration":62.1,"thumbnails":[{"id":"large","url":"https://i1.sndcdn.com/artworks-1-large.jpg","width":100},{"id":"t500x500","url":"https://i1.sndcdn.com/artworks-1-t500x500.jpg","width":500},{"id":"original","url":"https://i1.sndcdn.com/artworks-1-original.jpg","preference":10}]}
not json
{"title":"angel","uploader":"someone","duration":null,"thumbnails":[{"url":"https://i1.sndcdn.com/avatars-9-t500x500.jpg"}]}
{"title":"angel","channel":"tube","thumbnails":[{"url":"small","width":360},{"url":"big","width":720}]}"#;
        let hits = read(text);
        let pictures: Vec<_> = hits.iter().map(Hit::picture).collect();
        let first = "https://i1.sndcdn.com/artworks-1-t500x500.jpg";
        assert_eq!(pictures, [Some(first), None, Some("big")]);
        let small: Vec<_> = hits.iter().filter_map(Hit::small_picture).collect();
        assert!(small[0].ends_with("large.jpg") && small[2] == "small");
    }

    #[test]
    fn knows_links_from_words() {
        let soundcloud = |link: &str| Query::Link(Site::SoundCloud, link.into());
        let youtube = |link: &str| Query::Link(Site::YouTube, link.into());
        let a = "https://soundcloud.com/a/sets/b?si=1";
        let b = "https://on.soundcloud.com/xyz";
        let c = "https://music.youtube.com/playlist?list=PL1";
        let d = "https://youtu.be/dQw4w9WgXcQ";
        assert_eq!(Query::read(&format!(" {a}\n")), soundcloud(a));
        assert_eq!(Query::read(b), soundcloud(b));
        assert_eq!(Query::read(c), youtube(c));
        assert_eq!(Query::read(d), youtube(d));
        let bare = "www.youtube.com/watch?v=1";
        assert_eq!(
            Query::read(bare),
            youtube("https://www.youtube.com/watch?v=1")
        );
        let spotify = "https://open.spotify.com/playlist/1";
        assert_eq!(Query::read(spotify), Query::Spotify);
        for other in [
            "https://notsoundcloud.com/a",
            "https://youtube.com.evil.net/a",
            "https://youtube.com@evil.net/a",
            "http://127.0.0.1/a",
        ] {
            assert_eq!(Query::read(other), Query::Unknown, "{other}");
        }
        assert_eq!(Query::read("re: angel"), Query::Words("re: angel".into()));
    }

    #[test]
    fn works_out_names() {
        let hit = |title: &str, by: &str| Hit {
            title: title.into(),
            uploader: Some(by.into()),
            ..Hit::default()
        };
        let cases = [
            (
                "wifiskeleton - angel (Official Video)",
                "tube",
                "angel",
                "wifiskeleton",
            ),
            ("angel", "wifiskeleton", "angel", "wifiskeleton"),
            (
                "angel - Wifi Skeleton",
                "wifiskeleton",
                "angel",
                "Wifi Skeleton",
            ),
            (
                "angel - slowed",
                "wifiskeleton",
                "angel - slowed",
                "wifiskeleton",
            ),
            ("Oasis - Live Forever", "x", "Live Forever", "Oasis"),
            (
                "One More Time",
                "Daft Punk - Topic",
                "One More Time",
                "Daft Punk",
            ),
            (
                "A & B – song [feat. C] [4K]",
                "x",
                "song [feat. C]",
                "A & B",
            ),
            ("(official audio)", "x", "(official audio)", "x"),
            ("Щурците - Клетва (", "x", "Клетва (", "Щурците"),
        ];
        for (text, by, title, artist) in cases {
            assert_eq!(
                hit(text, by).names(),
                (title.into(), artist.into()),
                "{text}"
            );
        }
        let credited = Hit {
            track: Some("Song".into()),
            artists: Some(vec!["A".into(), "B".into()]),
            ..hit("whatever", "x")
        };
        assert_eq!(credited.names(), ("Song".into(), "A, B".into()));
    }

    #[test]
    fn measures_progress_and_explains_failures() {
        assert_eq!(fraction("50 200 NA NA NA"), Some(0.25));
        assert_eq!(fraction("50 NA 100.0 NA NA"), Some(0.5));
        assert_eq!(fraction("50 NA 100 3 4"), Some(0.75));
        assert_eq!(fraction("50 NA NA NA NA"), None);
        let error = "ERROR: [soundcloud] 1: Requested format is not available. Use --list";
        assert_eq!(explain(error), "only a preview of it is available");
        assert_eq!(explain("x\nERROR: odd thing"), "odd thing");
    }

    #[test]
    fn runs_programs_and_stops_them() {
        let shell = |script: &str| {
            let (program, flag) = if cfg!(windows) {
                ("cmd", "/c")
            } else {
                ("sh", "-c")
            };
            let mut command = Command::new(program);
            command.args([flag, script]);
            command
        };
        let going = AtomicBool::new(false);
        let mut lines = Vec::new();
        run(shell("echo one&& echo two"), &going, |line| {
            lines.push(line.to_string())
        })
        .unwrap();
        assert_eq!(lines, ["one", "two"]);
        assert!(run(shell("exit 3"), &going, |_| ()).is_err());

        let wait = if cfg!(windows) {
            "ping -n 30 127.0.0.1"
        } else {
            "sleep 30"
        };
        let started = Instant::now();
        let result = run(shell(wait), &AtomicBool::new(true), |_| ());
        assert_eq!(result.unwrap_err().to_string(), "stopped");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn spots_previews() {
        let hit = |formats: &str| {
            let text = format!(r#"{{"title":"a","formats":[{formats}]}}"#);
            serde_json::from_str::<Hit>(&text).unwrap()
        };
        let preview = r#"{"format_id":"http_mp3_1_0_preview"}"#;
        assert!(hit(preview).only_preview());
        assert!(!hit(&format!(r#"{preview},{{"format_id":"hls_aac_160k"}}"#)).only_preview());
        assert!(!hit("").only_preview());
    }
}
