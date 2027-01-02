//! Downloads songs in the background and puts them in the library.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use lofty::config::WriteOptions;
use lofty::file::TaggedFileExt;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::tag::{Accessor, Tag, TagExt};
use serde::{Deserialize, Serialize};

use crate::db::Library;
use crate::ytdlp::{self, Hit};
use crate::{covers, online, remux, scanner, tools, volume};

/// Songs downloaded at once. More would get the sites annoyed.
const AT_ONCE: usize = 4;
/// The same after a site complained about too many requests, and how long to wait then.
const CAREFUL: usize = 2;
const COOL_DOWN: Duration = Duration::from_secs(45);
/// How far a download's length in seconds may be off from what was promised.
const SAME_LENGTH: f64 = 3.0;
/// How often progress is reported, at most.
const REPORT_EVERY: Duration = Duration::from_millis(200);

/// One song to download.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    #[serde(skip)]
    pub id: u64,
    pub link: String,
    /// The upload's own name, such as "YouTube:dQw4w9WgXcQ".
    pub source: String,
    pub title: String,
    pub artist: String,
    /// A small cover to show meanwhile.
    pub picture: Option<String>,
    /// The playlist it goes into, and where.
    pub playlist: Option<(i64, i64)>,
    /// Set when the song is known for certain, so its names don't come from the upload.
    #[serde(default)]
    pub known: Option<Known>,
    /// Why it failed, for the next time the app starts.
    #[serde(default)]
    pub failed: Option<String>,
}

/// What a song really is, for when an upload's own word isn't needed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Known {
    pub album: Option<String>,
    pub cover: Option<String>,
    /// In seconds. A download of another length is refused.
    pub length: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Waiting,
    /// From 0 to 1.
    Running(f32),
    /// Done downloading, and being put in the library.
    Saving,
    /// With the song's ID in the library.
    Done(i64),
    Failed(String),
}

impl Step {
    pub fn is_over(&self) -> bool {
        matches!(self, Self::Done(_) | Self::Failed(_))
    }
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Job>,
    /// Set to stop a running download.
    running: HashMap<u64, Arc<AtomicBool>>,
    quit: bool,
    /// Fewer at once from now on.
    careful: bool,
}

pub struct Downloads {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    next_id: AtomicU64,
    /// Where files are put together before they move to the music folder.
    workshop: PathBuf,
}

impl Downloads {
    /// `report` runs on the background threads.
    pub fn new(data: &Path, report: impl Fn(u64, Step) + Clone + Send + 'static) -> Self {
        let workshop = data.join("downloading");
        // Left over from a crash.
        let _ = std::fs::remove_dir_all(&workshop);
        let queue = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        for number in 0..AT_ONCE {
            let (queue, report) = (queue.clone(), report.clone());
            let (workshop, database) = (workshop.clone(), data.join("library.db"));
            std::thread::spawn(move || work(number, &queue, &workshop, &database, report));
        }
        Self {
            queue,
            next_id: AtomicU64::new(1),
            workshop,
        }
    }

    /// Queues a job and returns its new ID.
    pub fn add(&self, job: Job) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut queue = self.queue.0.lock().unwrap();
        queue.waiting.push_back(Job { id, ..job });
        self.queue.1.notify_all();
        id
    }

    /// Nothing more is reported about a cancelled job.
    pub fn cancel(&self, id: u64) {
        let mut queue = self.queue.0.lock().unwrap();
        queue.waiting.retain(|job| job.id != id);
        if let Some(stop) = queue.running.remove(&id) {
            stop.store(true, Ordering::Relaxed);
        }
    }

    /// Stops everything, for when the app closes.
    pub fn stop(&self) {
        let mut queue = self.queue.0.lock().unwrap();
        queue.quit = true;
        queue.waiting.clear();
        for (_, stop) in queue.running.drain() {
            stop.store(true, Ordering::Relaxed);
        }
        self.queue.1.notify_all();
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.workshop);
    }
}

fn work(
    number: usize,
    queue: &(Mutex<Queue>, Condvar),
    workshop: &Path,
    database: &Path,
    report: impl Fn(u64, Step),
) {
    loop {
        let (job, stop) = {
            let mut queue = queue
                .1
                .wait_while(queue.0.lock().unwrap(), |queue| {
                    let resting = queue.careful && number >= CAREFUL;
                    !queue.quit && (resting || queue.waiting.is_empty())
                })
                .unwrap();
            if queue.quit {
                return;
            }
            let Some(job) = queue.waiting.pop_front() else {
                continue;
            };
            let stop = Arc::new(AtomicBool::new(false));
            queue.running.insert(job.id, stop.clone());
            (job, stop)
        };
        let tell = |step| {
            if !stop.load(Ordering::Relaxed) {
                report(job.id, step);
            }
        };
        tell(Step::Running(0.0));
        let folder = workshop.join(job.id.to_string());
        let mut result = fetch(&job, &folder, database, &stop, &tell);
        let refused = |result: &Result<i64>| {
            let error = result.as_ref().err();
            error.is_some_and(|error| error.to_string().contains(ytdlp::TOO_MANY))
        };
        if refused(&result) {
            queue.0.lock().unwrap().careful = true;
            tell(Step::Waiting);
            let until = Instant::now() + COOL_DOWN;
            while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
            }
            result = fetch(&job, &folder, database, &stop, &tell);
        }
        let _ = std::fs::remove_dir_all(&folder);
        queue.0.lock().unwrap().running.remove(&job.id);
        tell(match result {
            Ok(track) => Step::Done(track),
            Err(error) => Step::Failed(format!("{error:#}")),
        });
    }
}

fn fetch(
    job: &Job,
    folder: &Path,
    database: &Path,
    stop: &AtomicBool,
    tell: &impl Fn(Step),
) -> Result<i64> {
    let mut library = Library::open(database)?;
    // Before the download, so an unplugged drive is noticed right away.
    let music = music_folder(&library)?;

    let mut last = Instant::now();
    let mut download = || {
        let _ = std::fs::remove_dir_all(folder);
        std::fs::create_dir_all(folder)?;
        ytdlp::download(&job.link, folder, stop, |part| {
            if last.elapsed() >= REPORT_EVERY {
                last = Instant::now();
                tell(Step::Running(part));
            }
        })
    };
    let (file, hit) = match download() {
        Ok(done) => done,
        Err(error) => {
            let message = error.to_string();
            let hopeless = [ytdlp::TOO_MANY, ytdlp::PREVIEW];
            if stop.load(Ordering::Relaxed) || hopeless.iter().any(|m| message.contains(m)) {
                return Err(error);
            }
            // The site may have changed since yt-dlp was last updated.
            if !tools::update_ytdlp(Duration::from_secs(60 * 60)).unwrap_or(false) {
                return Err(error);
            }
            download()?
        }
    };
    tell(Step::Saving);

    let file = remux::tidy(&file)?;
    ensure!(scanner::is_audio(&file), "unsupported kind of file");
    let (title, artist) = match &job.known {
        Some(_) => (job.title.clone(), job.artist.clone()),
        None => hit.names(),
    };
    let known = job.known.as_ref();
    if let Some(promised) = known.and_then(|known| known.length) {
        let (meta, _) = crate::tags::read(&file)?;
        let length = meta.duration_ms.context("damaged audio file")? as f64 / 1000.0;
        ensure!(
            (length - promised).abs() <= SAME_LENGTH,
            "it turned out to be another version"
        );
    }
    let album = known.map_or(hit.album.as_deref(), |known| known.album.as_deref());
    let official = known.and_then(|known| known.cover.as_deref());
    let found = official.or(hit.picture()).and_then(|url| {
        let picture = online::Client::default().download(url).ok()?;
        Some((url, covers::for_song(picture)?))
    });
    let (address, cover) = found.unzip();
    // A song without tags is still better than none.
    let _ = write_tags(&file, &title, &artist, album, cover);
    ensure!(!stop.load(Ordering::Relaxed), "stopped");

    let saved = put_away(&file, &music, &format!("{artist} - {title}"))?;
    let track = scanner::add_file(&mut library, &saved)?;
    library.remember_download(&job.source, track)?;
    if let Some(address) = address {
        library.save_cover_link(track, address)?;
    }
    if let Some((playlist, position)) = job.playlist {
        library.place_in_playlist(playlist, track, position)?;
    }
    Ok(track)
}

/// The music folder that new songs go into.
pub fn music_folder(library: &Library) -> Result<PathBuf> {
    let roots = library.roots()?;
    ensure!(!roots.is_empty(), "add your music folder first");
    let drives = volume::online();
    let folders = roots
        .iter()
        .filter_map(|(serial, path)| Some(drives.get(serial)?.join(path)));
    match folders.into_iter().find(|folder| folder.is_dir()) {
        Some(folder) => Ok(folder),
        None => bail!("your music drive is not connected"),
    }
}

fn write_tags(
    file: &Path,
    title: &str,
    artist: &str,
    album: Option<&str>,
    cover: Option<Vec<u8>>,
) -> Result<()> {
    let kind = lofty::read_from_path(file)?.primary_tag_type();
    let mut tag = Tag::new(kind);
    tag.set_title(title.into());
    tag.set_artist(artist.into());
    if let Some(album) = album {
        tag.set_album(album.into());
    }
    if let Some(cover) = cover {
        let cover = Picture::unchecked(cover)
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Jpeg);
        tag.push_picture(cover.build());
    }
    Ok(tag.save_to_path(file, WriteOptions::default())?)
}

/// Moves a finished file into the music folder under a name that is still free there.
fn put_away(file: &Path, folder: &Path, name: &str) -> Result<PathBuf> {
    let extension = file.extension().and_then(|e| e.to_str()).unwrap_or("mp3");
    let name = file_name(name);
    // Usually another drive, so this copies. A half-written copy never looks like a song.
    let id = file
        .parent()
        .and_then(|f| f.file_name())
        .unwrap_or_default();
    let part = folder.join(format!("rustify-{}.part", id.to_string_lossy()));
    let moved = std::fs::copy(file, &part)
        .map_err(anyhow::Error::from)
        .and_then(|_| {
            // Two downloads can end up with the same name at the same time.
            static NAMING: Mutex<()> = Mutex::new(());
            let _naming = NAMING.lock().unwrap_or_else(|e| e.into_inner());
            let names = (1..1000).map(|n| match n {
                1 => format!("{name}.{extension}"),
                n => format!("{name} ({n}).{extension}"),
            });
            let mut paths = names.map(|name| folder.join(name));
            let path = paths.find(|path| !path.exists()).context("no free name")?;
            std::fs::rename(&part, &path)?;
            Ok(path)
        });
    if moved.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    moved.context("could not write to your music folder")
}

/// Makes a name that Windows accepts.
fn file_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| match c {
            '"' => '\'',
            '/' | '\\' | '|' | ':' | '*' | '?' | '<' | '>' => '_',
            c if c.is_control() => ' ',
            c => c,
        })
        .take(140)
        .collect();
    let clean = clean.trim().trim_end_matches(['.', ' ']);
    let stem = clean.split('.').next().unwrap_or_default().trim();
    let reserved = ["con", "prn", "aux", "nul"].contains(&stem.to_lowercase().as_str())
        || (stem.len() == 4
            && (stem.to_lowercase().starts_with("com") || stem.to_lowercase().starts_with("lpt")));
    match clean {
        "" => "Untitled".into(),
        clean if reserved => format!("_{clean}"),
        clean => clean.into(),
    }
}

/// A job for a search result, if it can be downloaded at all.
pub fn job(hit: &Hit, playlist: Option<(i64, i64)>) -> Option<Job> {
    let (title, artist) = hit.names();
    Some(Job {
        id: 0,
        link: hit.link()?.into(),
        source: hit.source()?,
        title,
        artist,
        picture: hit.small_picture().map(Into::into),
        playlist,
        known: None,
        failed: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_files_safely() {
        let cases = [
            ("AC/DC - \"T.N.T.\"", "AC_DC - 'T.N.T.'"),
            ("a - what? ...", "a - what_"),
            ("..\\..\\x", ".._.._x"),
            ("NUL", "_NUL"),
            ("com1.x", "_com1.x"),
            (" ", "Untitled"),
            ("Щурците - Клетва", "Щурците - Клетва"),
        ];
        for (name, expected) in cases {
            assert_eq!(file_name(name), expected, "{name}");
        }
        assert_eq!(file_name(&"я".repeat(300)).chars().count(), 140);
    }

    #[test]
    fn tags_and_puts_songs_away() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let (shop, music) = (folder.path().join("7"), folder.path().join("music"));
        std::fs::create_dir_all(&shop)?;
        std::fs::create_dir_all(&music)?;
        let file = shop.join("audio.wav");
        std::fs::write(&file, crate::decoder::tests::counting_wav(8000, 8000))?;
        write_tags(&file, "angel", "wifiskeleton", None, Some(vec![1, 2, 3]))?;

        let first = put_away(&file, &music, "wifiskeleton - angel")?;
        let second = put_away(&file, &music, "wifiskeleton - angel")?;
        assert_eq!(first, music.join("wifiskeleton - angel.wav"));
        assert_eq!(second, music.join("wifiskeleton - angel (2).wav"));
        let (meta, _) = crate::tags::read(&first)?;
        assert_eq!(meta.title, "angel");
        assert_eq!(meta.artist.as_deref(), Some("wifiskeleton"));
        assert_eq!(crate::tags::cover(&first), Some(vec![1, 2, 3]));
        assert_eq!(std::fs::read_dir(&music)?.count(), 2);
        Ok(())
    }
}
