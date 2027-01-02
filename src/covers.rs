//! Finds covers and paints backdrops on background threads. Covers are kept on disk as small
//! JPEGs, so the music drive and the internet are only needed the first time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageReader, RgbImage};
use slint::{Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};

use crate::db::Track;
use crate::theme::{Look, Rgb, Theme};
use crate::{backdrop, online, stage, tags, tools, volume};

/// Side of the covers kept on disk.
const LARGE: u32 = 360;
const SMALL: u32 = 84;
/// Side of the covers on cards, which are never shown larger. Keeping the whole picture in RAM
/// would take twice as much.
const CARD: u32 = 256;
/// Side of the sharper copy for the cover screen, kept next to the other if there is one.
const BIG: u32 = 1000;

/// How long to wait before looking online again for a song nobody knew.
const LOOK_AGAIN: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Written into the mark of a miss when SoundCloud and YouTube were searched as well.
const EVERYWHERE: &str = "everywhere";
const RETRY_CONNECTION: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Size {
    /// For rows in lists.
    Small,
    /// For cards and the current song.
    Large,
}

/// What a cover belongs to.
#[derive(Clone, Debug)]
pub enum Subject {
    Song(Box<Track>),
    Artist(String),
}

/// The same, small enough to look things up by.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Song(i64),
    Artist(String),
}

impl Subject {
    pub fn key(&self) -> Key {
        match self {
            Self::Song(track) => Key::Song(track.id),
            Self::Artist(name) => Key::Artist(name.to_lowercase()),
        }
    }
}

pub struct Backdrop {
    pub picture: SharedPixelBuffer<Rgb8Pixel>,
    pub accent: Option<Rgb>,
    pub top: Rgb,
    pub average: Rgb,
}

pub enum Done {
    Cover(Key, Size, Option<SharedPixelBuffer<Rgb8Pixel>>),
    /// These had no cover before and do now.
    Found(Vec<Key>),
    Backdrop(Backdrop),
    /// For the cover screen, along with which song it is for.
    Stage(i64, Box<Stage>),
}

/// Everything the cover screen shows of a song.
pub struct Stage {
    pub cover: Option<SharedPixelBuffer<Rgb8Pixel>>,
    pub mist: SharedPixelBuffer<Rgb8Pixel>,
    pub cloud: SharedPixelBuffer<Rgba8Pixel>,
    pub glow: SharedPixelBuffer<Rgba8Pixel>,
    pub accent: Rgb,
}

pub enum Source {
    None,
    Cover(Box<Track>),
    Picture(PathBuf),
}

pub struct BackdropJob {
    pub theme: Theme,
    pub look: Look,
    pub source: Source,
    /// Whose cover the accent comes from.
    pub accent_from: Option<Box<Track>>,
}

#[derive(Default)]
struct Jobs {
    /// Newest first, since that is what is on screen.
    covers: Vec<(Subject, Size)>,
    /// Songs to check for a missing cover when there is nothing better to do.
    idle: Vec<Track>,
    /// Only the latest one matters while a slider is being dragged.
    backdrop: Option<BackdropJob>,
    stage: Option<Box<Track>>,
    quit: bool,
}

pub struct Covers {
    jobs: Arc<(Mutex<Jobs>, Condvar)>,
    folder: PathBuf,
    online: Arc<AtomicBool>,
}

impl Covers {
    /// `done` runs on the background threads. `online` allows looking covers up.
    pub fn new(
        folder: PathBuf,
        online: bool,
        done: impl Fn(Done) + Clone + Send + 'static,
    ) -> Self {
        let jobs = Arc::new((Mutex::new(Jobs::default()), Condvar::new()));
        let online = Arc::new(AtomicBool::new(online));
        let (missing, inbox) = channel();
        let finder = Finder {
            folder: folder.clone(),
            online: online.clone(),
            inbox,
        };
        let worker = Worker {
            jobs: jobs.clone(),
            folder: folder.clone(),
            online: online.clone(),
            missing,
            drives: HashMap::new(),
            drives_checked: None,
            picture: None,
        };
        let found = done.clone();
        std::thread::spawn(move || worker.run(done));
        std::thread::spawn(move || finder.run(found));
        Self {
            jobs,
            folder,
            online,
        }
    }

    pub fn request(&self, subject: Subject, size: Size) {
        self.add(|jobs| jobs.covers.push((subject, size)));
    }

    /// Looks for the covers of all of these in the background, not just of the ones on screen.
    pub fn find_missing(&self, tracks: Vec<Track>) {
        self.add(|jobs| jobs.idle = tracks);
    }

    pub fn allow_online(&self, allowed: bool) {
        self.online.store(allowed, Ordering::Relaxed);
    }

    /// The song's cover file, if it has one already.
    pub fn file(&self, track: &Track) -> Option<PathBuf> {
        let file = self.folder.join(cache_name(track));
        let size = std::fs::metadata(&file).ok()?.len();
        (size > 0).then_some(file)
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn paint(&self, job: BackdropJob) {
        self.add(|jobs| jobs.backdrop = Some(job));
    }

    /// Gets a song ready for the cover screen.
    pub fn stage(&self, track: Track) {
        self.add(|jobs| jobs.stage = Some(Box::new(track)));
    }

    fn add(&self, change: impl FnOnce(&mut Jobs)) {
        change(&mut self.jobs.0.lock().unwrap());
        self.jobs.1.notify_one();
    }
}

impl Drop for Covers {
    fn drop(&mut self) {
        self.add(|jobs| jobs.quit = true);
    }
}

struct Worker {
    jobs: Arc<(Mutex<Jobs>, Condvar)>,
    folder: PathBuf,
    online: Arc<AtomicBool>,
    /// Songs for the finder to look up.
    missing: Sender<Wanted>,
    drives: HashMap<String, PathBuf>,
    drives_checked: Option<Instant>,
    /// The last background picture, so dragging a slider doesn't decode it over and over.
    picture: Option<(PathBuf, RgbImage)>,
}

impl Worker {
    fn run(mut self, done: impl Fn(Done)) {
        let _ = std::fs::create_dir_all(&self.folder);
        loop {
            let (stage, backdrop, cover, idle) = {
                let (lock, wake) = &*self.jobs;
                let mut jobs = wake
                    .wait_while(lock.lock().unwrap(), |jobs| {
                        !jobs.quit
                            && jobs.stage.is_none()
                            && jobs.backdrop.is_none()
                            && jobs.covers.is_empty()
                            && jobs.idle.is_empty()
                    })
                    .unwrap();
                if jobs.quit {
                    return;
                }
                let stage = jobs.stage.take();
                let backdrop = jobs.backdrop.take();
                let first = stage.is_some() || backdrop.is_some();
                let cover = (!first).then(|| jobs.covers.pop()).flatten();
                let busy = first || cover.is_some();
                let idle = (!busy).then(|| jobs.idle.pop()).flatten();
                (stage, backdrop, cover, idle)
            };
            if let Some(track) = stage {
                done(Done::Stage(track.id, Box::new(self.stage(&track))));
            }
            if let Some(track) = idle {
                self.cover(&track);
            }
            if let Some(job) = backdrop {
                done(Done::Backdrop(self.paint(job)));
            }
            if let Some((subject, size)) = cover {
                let cover = match &subject {
                    Subject::Song(track) => self.cover(track),
                    Subject::Artist(name) => self.saved(&artist_file(name)).flatten(),
                };
                let cover = cover.map(|cover| {
                    let side = match size {
                        Size::Large => CARD.min(cover.width()),
                        Size::Small => SMALL,
                    };
                    image::imageops::resize(&cover, side, side, FilterType::Triangle)
                });
                done(Done::Cover(
                    subject.key(),
                    size,
                    cover.as_ref().map(to_buffer),
                ));
            }
        }
    }

    fn stage(&mut self, track: &Track) -> Stage {
        let cover = self.big(track);
        let blank = || {
            // The colours its tile has in lists.
            let hue = (track.id * 47).rem_euclid(360) as f32;
            let colours = [(hue, 0.45, 0.42), ((hue + 50.0) % 360.0, 0.6, 0.2)];
            let [from, to] = colours.map(|(h, s, l)| backdrop::from_hsl(h, s, l).0.map(f32::from));
            RgbImage::from_fn(64, 64, |x, y| {
                let part = (x + y) as f32 / 126.0;
                image::Rgb(std::array::from_fn(|i| {
                    (from[i] + (to[i] - from[i]) * part) as u8
                }))
            })
        };
        let scene = match &cover {
            Some(cover) => stage::scene(cover),
            None => stage::scene(&blank()),
        };
        Stage {
            cover: cover.as_ref().map(to_buffer),
            mist: to_buffer(&scene.mist),
            cloud: to_rgba_buffer(&scene.cloud),
            glow: to_rgba_buffer(&scene.glow),
            accent: scene.accent,
        }
    }

    /// The sharpest cover there is. Looks for a better one online if it isn't sharp.
    fn big(&mut self, track: &Track) -> Option<RgbImage> {
        let name = cache_name(track);
        if let Some(big) = self.saved(&big_name(&name)).flatten() {
            return Some(big);
        }
        let cover = self.cover(track)?;
        let path = self
            .drive(&track.volume)
            .map(|drive| drive.join(&track.rel_path));
        let own = path
            .and_then(|path| tags::cover(&path))
            .and_then(|bytes| decode(ImageReader::new(std::io::Cursor::new(bytes))))
            .map(|picture| cropped(picture, BIG));
        if let Some(own) = own {
            // One chosen by hand counts more than the file's own.
            if own.width() > cover.width() && look_alike(&own, &cover) {
                return Some(own);
            }
        }
        let tried = self.folder.join(big_name(&name)).exists();
        if !tried && self.online.load(Ordering::Relaxed) {
            let _ = self.missing.send(Wanted {
                track: track.clone(),
                sharper: true,
            });
        }
        Some(cover)
    }

    fn paint(&mut self, job: BackdropJob) -> Backdrop {
        let picture = match &job.source {
            Source::None => None,
            Source::Cover(track) => self.cover(track),
            Source::Picture(path) => self.picture(path),
        };
        let accent = job.accent_from.and_then(|track| {
            let dark = job.theme.text.luminance() > 0.5;
            backdrop::accent(&self.cover(&track)?, dark)
        });
        let painted = backdrop::paint(&job.theme, &job.look, picture.as_ref());
        Backdrop {
            picture: to_buffer(&painted),
            accent,
            top: backdrop::top_edge(&painted),
            average: backdrop::average(&painted),
        }
    }

    fn picture(&mut self, path: &Path) -> Option<RgbImage> {
        if self
            .picture
            .as_ref()
            .is_none_or(|(cached, _)| cached != path)
        {
            let picture = decode(ImageReader::open(path).ok()?)?;
            let picture = if picture.width() > 1600 {
                let height = (picture.height() as u64 * 1600 / picture.width() as u64).max(1);
                image::imageops::resize(&picture, 1600, height as u32, FilterType::Triangle)
            } else {
                picture
            };
            self.picture = Some((path.into(), picture));
        }
        self.picture.as_ref().map(|(_, picture)| picture.clone())
    }

    /// A cover from the disk cache. An empty file means there is none, `None` that it was never
    /// looked for.
    fn saved(&self, name: &str) -> Option<Option<RgbImage>> {
        Some(decode(ImageReader::open(self.folder.join(name)).ok()?))
    }

    /// From the disk cache, or else from the song itself.
    fn cover(&mut self, track: &Track) -> Option<RgbImage> {
        let name = cache_name(track);
        let cover = match self.saved(&name) {
            Some(cover) => cover,
            None => {
                let path = self.drive(&track.volume)?.join(&track.rel_path);
                if !path.exists() {
                    return None;
                }
                let cover = tags::cover(&path)
                    .and_then(|bytes| decode(ImageReader::new(std::io::Cursor::new(bytes))))
                    .or_else(|| folder_cover(path.parent()?))
                    .map(square);
                let _ = save(&self.folder.join(&name), cover.as_ref());
                cover
            }
        };
        if cover.is_none() && self.online.load(Ordering::Relaxed) && !self.looked_recently(&name) {
            let _ = self.missing.send(Wanted {
                track: track.clone(),
                sharper: false,
            });
        }
        cover
    }

    fn looked_recently(&self, name: &str) -> bool {
        let mark = self.folder.join(miss_name(name));
        let Ok(extent) = std::fs::read_to_string(&mark) else {
            return false;
        };
        // Installing yt-dlp later makes another look worthwhile.
        if extent != EVERYWHERE && tools::ytdlp().is_some() {
            return false;
        }
        let looked = std::fs::metadata(&mark).and_then(|mark| mark.modified());
        looked.is_ok_and(|at| {
            SystemTime::now()
                .duration_since(at)
                .is_ok_and(|age| age < LOOK_AGAIN)
        })
    }

    fn drive(&mut self, serial: &str) -> Option<PathBuf> {
        let stale = self
            .drives_checked
            .is_none_or(|at| at.elapsed() > Duration::from_secs(5));
        if stale {
            self.drives = volume::online();
            self.drives_checked = Some(Instant::now());
        }
        self.drives.get(serial).cloned()
    }
}

struct Wanted {
    track: Track,
    /// It has a cover, but a small one.
    sharper: bool,
}

/// Looks up songs without a cover online, one at a time.
struct Finder {
    folder: PathBuf,
    online: Arc<AtomicBool>,
    inbox: Receiver<Wanted>,
}

impl Finder {
    fn run(self, done: impl Fn(Done)) {
        let mut client = None;
        let mut queue: Vec<Wanted> = Vec::new();
        loop {
            if queue.is_empty() {
                let Ok(wanted) = self.inbox.recv() else {
                    return;
                };
                queue.push(wanted);
            }
            queue.extend(self.inbox.try_iter());
            // The newest is the one on screen.
            let Some(wanted) = queue.pop() else {
                continue;
            };
            let same = |other: &Wanted| {
                other.track.id == wanted.track.id && other.sharper == wanted.sharper
            };
            queue.retain(|other| !same(other));
            if !self.online.load(Ordering::Relaxed) {
                queue.clear();
                continue;
            }
            let client = client.get_or_insert_with(online::Client::default);
            let found = if wanted.sharper {
                self.sharpen(client, &wanted.track)
            } else {
                self.find(client, &wanted.track)
            };
            match found {
                Ok(found) if !found.is_empty() => done(Done::Found(found)),
                Ok(_) => {}
                Err(_) => {
                    // To the back, in case it is only this one that fails.
                    queue.insert(0, wanted);
                    std::thread::sleep(RETRY_CONNECTION);
                }
            }
        }
    }

    /// Gets a larger copy of a cover that is there already.
    fn sharpen(&self, client: &mut online::Client, track: &Track) -> Result<Vec<Key>> {
        let name = cache_name(track);
        let big = self.folder.join(big_name(&name));
        let (Some(artist), false) = (&track.artist, big.exists()) else {
            return Ok(Vec::new());
        };
        let length = track
            .duration_ms
            .map(|ms| Duration::from_millis(ms.max(0) as u64));
        let found = client.look_up(&track.title, artist, length)?;
        let found = found
            .cover
            .and_then(|bytes| decode(ImageReader::new(std::io::Cursor::new(bytes))))
            .map(|picture| cropped(picture, BIG));
        let now = ImageReader::open(self.folder.join(&name))
            .ok()
            .and_then(decode);
        let better = found.zip(now).filter(|(found, now)| {
            // Anything else would swap the picture the user knows for another.
            found.width() > now.width() && look_alike(found, now)
        });
        // An empty file remembers that there is nothing better.
        save(&big, better.as_ref().map(|(found, _)| found))?;
        Ok(better.map(|_| Key::Song(track.id)).into_iter().collect())
    }

    fn find(&self, client: &mut online::Client, track: &Track) -> Result<Vec<Key>> {
        let name = cache_name(track);
        let Some(artist) = &track.artist else {
            return Ok(Vec::new());
        };
        // It may have been found or chosen by hand since it was requested.
        let size = std::fs::metadata(self.folder.join(&name)).map_or(0, |m| m.len());
        if size > 0 {
            return Ok(Vec::new());
        }

        let length = track
            .duration_ms
            .map(|ms| Duration::from_millis(ms.max(0) as u64));
        let found = client.look_up(&track.title, artist, length)?;
        let picture =
            |bytes: Option<Vec<u8>>| decode(ImageReader::new(std::io::Cursor::new(bytes?)));
        let mut keys = Vec::new();
        match picture(found.cover) {
            Some(cover) => {
                save_both(&self.folder, &name, cover)?;
                keys.push(Key::Song(track.id));
            }
            None => {
                let extent = if found.searched_uploads {
                    EVERYWHERE
                } else {
                    ""
                };
                std::fs::write(self.folder.join(miss_name(&name)), extent)?;
            }
        }
        if let Some(face) = picture(found.artist_picture).map(square) {
            let artist = online::lead(artist);
            let file = self.folder.join(artist_file(artist));
            if !file.exists() {
                save(&file, Some(&face))?;
                keys.push(Key::Artist(artist.to_lowercase()));
            }
        }
        Ok(keys)
    }
}

/// Uses a picture from disk as a song's cover. The song itself is not changed.
pub fn choose(folder: &Path, track: &Track, picture: &Path) -> Result<()> {
    let picture = decode(ImageReader::open(picture)?).context("that is not a picture")?;
    save_both(folder, &cache_name(track), picture)
}

/// Saves a cover, and a sharper copy for the cover screen if it is large enough.
fn save_both(folder: &Path, name: &str, picture: RgbImage) -> Result<()> {
    let big = cropped(picture, BIG);
    save(
        &folder.join(big_name(name)),
        Some(&big).filter(|big| big.width() > LARGE),
    )?;
    save(&folder.join(name), Some(&square(big)))
}

/// Whether two pictures show the same thing, whatever their sizes.
fn look_alike(a: &RgbImage, b: &RgbImage) -> bool {
    let [a, b] = [a, b].map(|p| image::imageops::resize(p, 16, 16, FilterType::Triangle));
    let apart: u32 = a
        .as_raw()
        .iter()
        .zip(b.as_raw())
        .map(|(a, b)| a.abs_diff(*b) as u32)
        .sum();
    apart / (a.as_raw().len() as u32) < 14
}

/// Whether a downloaded picture is the same cover as the one in this file.
pub fn is_same(file: &Path, picture: Vec<u8>) -> bool {
    let known = ImageReader::open(file).ok().and_then(decode);
    let picture = decode(ImageReader::new(std::io::Cursor::new(picture)));
    let both = known.zip(picture);
    both.is_some_and(|(known, picture)| look_alike(&square(known), &square(picture)))
}

/// Writes a cover, or an empty file to remember that there is none.
fn save(path: &Path, cover: Option<&RgbImage>) -> Result<()> {
    let mut file = Vec::new();
    if let Some(cover) = cover {
        JpegEncoder::new_with_quality(&mut file, 88).encode_image(cover)?;
    }
    Ok(std::fs::write(path, file)?)
}

/// A downloaded picture as a square JPEG to put in a song.
pub fn for_song(picture: Vec<u8>) -> Option<Vec<u8>> {
    let picture = decode(ImageReader::new(std::io::Cursor::new(picture)))?;
    let mut file = Vec::new();
    JpegEncoder::new_with_quality(&mut file, 90)
        .encode_image(&cropped(picture, 600))
        .ok()?;
    Some(file)
}

/// A downloaded picture at the size of a list row.
pub fn for_row(picture: Vec<u8>) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
    let picture = decode(ImageReader::new(std::io::Cursor::new(picture)))?;
    Some(to_buffer(&cropped(picture, SMALL)))
}

fn decode<R: std::io::BufRead + std::io::Seek>(reader: ImageReader<R>) -> Option<RgbImage> {
    // Covers come from anywhere, so don't let a hostile one eat all memory.
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(256 * 1024 * 1024);
    let mut reader = reader.with_guessed_format().ok()?;
    reader.limits(limits);
    let picture = reader.decode().ok()?;
    (picture.width() > 0 && picture.height() > 0).then(|| picture.into_rgb8())
}

fn folder_cover(folder: &Path) -> Option<RgbImage> {
    ["cover.jpg", "folder.jpg", "cover.png", "folder.png"]
        .iter()
        .find_map(|name| decode(ImageReader::open(folder.join(name)).ok()?))
}

fn square(cover: RgbImage) -> RgbImage {
    cropped(cover, LARGE)
}

/// Cuts out the middle square, at most `most` pixels wide.
fn cropped(cover: RgbImage, most: u32) -> RgbImage {
    let side = cover.width().min(cover.height());
    let left = (cover.width() - side) / 2;
    let top = (cover.height() - side) / 2;
    let middle = image::imageops::crop_imm(&cover, left, top, side, side).to_image();
    if side <= most {
        middle
    } else {
        image::imageops::resize(&middle, most, most, FilterType::CatmullRom)
    }
}

fn to_buffer(picture: &RgbImage) -> SharedPixelBuffer<Rgb8Pixel> {
    SharedPixelBuffer::clone_from_slice(picture.as_raw(), picture.width(), picture.height())
}

pub fn to_rgba_buffer(picture: &image::RgbaImage) -> SharedPixelBuffer<Rgba8Pixel> {
    SharedPixelBuffer::clone_from_slice(picture.as_raw(), picture.width(), picture.height())
}

/// Names a cover after its song's file and modification time, so new tags get a new cover.
fn cache_name(track: &Track) -> String {
    let mtime = track.mtime.to_le_bytes();
    let parts = [track.volume.as_bytes(), track.rel_path.as_bytes(), &mtime];
    format!("{:016x}.jpg", hash(&parts.concat()))
}

fn artist_file(name: &str) -> String {
    format!("artist-{:016x}.jpg", hash(name.to_lowercase().as_bytes()))
}

fn big_name(name: &str) -> String {
    name.replace(".jpg", "-big.jpg")
}

/// Marks a cover that was looked for online and not found.
fn miss_name(name: &str) -> String {
    name.replace(".jpg", ".miss")
}

/// FNV-1a, because the standard hasher may change between Rust versions.
pub fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ byte as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::online::tests::{server, DEEZER_SONGS};

    fn track(title: &str, artist: &str) -> Track {
        Track {
            id: 5,
            title: title.into(),
            artist: Some(artist.into()),
            album: None,
            album_artist: None,
            codec: "mp3".into(),
            duration_ms: None,
            missing: false,
            volume: "AA".into(),
            rel_path: format!("{title}.mp3"),
            mtime: 1,
            added_at: 0,
            liked_at: None,
            played_at: None,
        }
    }

    fn png(colour: u8) -> Vec<u8> {
        let mut file = std::io::Cursor::new(Vec::new());
        let picture = RgbImage::from_pixel(500, 400, image::Rgb([colour; 3]));
        picture
            .write_to(&mut file, image::ImageFormat::Png)
            .unwrap();
        file.into_inner()
    }

    #[test]
    fn finds_saves_and_remembers() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let host = server(vec![
            ("/deezer", DEEZER_SONGS.into()),
            ("/itunes", r#"{"results":[]}"#.into()),
            ("/cover", png(200)),
            ("/face", png(90)),
        ]);
        let (deezer, itunes) = (format!("{host}/deezer"), format!("{host}/itunes"));
        let mut client = online::Client::with_servers(&deezer, &itunes);
        let (_, inbox) = channel();
        let finder = Finder {
            folder: folder.path().into(),
            online: Arc::new(AtomicBool::new(true)),
            inbox,
        };

        let angel = track("angel", "wifiskeleton, aeter");
        let found = finder.find(&mut client, &angel)?;
        assert_eq!(found, [Key::Song(5), Key::Artist("wifiskeleton".into())]);
        let saved = |name: &str| decode(ImageReader::open(folder.path().join(name)).unwrap());
        assert_eq!(
            saved(&cache_name(&angel)).unwrap().dimensions(),
            (LARGE, LARGE)
        );
        // The picture was 500 by 400, so there is a sharper copy of it too.
        assert_eq!(saved(&big_name(&cache_name(&angel))).unwrap().width(), 400);
        assert!(saved(&artist_file("WifiSkeleton")).is_some());
        // Nothing left to do for it.
        assert!(finder.find(&mut client, &angel)?.is_empty());

        // Covers from before there were sharper copies get one, unless it shows something else.
        let big = folder.path().join(big_name(&cache_name(&angel)));
        std::fs::remove_file(&big)?;
        assert_eq!(finder.sharpen(&mut client, &angel)?, [Key::Song(5)]);
        assert!(finder.sharpen(&mut client, &angel)?.is_empty());
        std::fs::remove_file(&big)?;
        let other = RgbImage::from_pixel(360, 360, image::Rgb([20; 3]));
        save(&folder.path().join(cache_name(&angel)), Some(&other))?;
        assert!(finder.sharpen(&mut client, &angel)?.is_empty());
        assert_eq!(std::fs::metadata(&big)?.len(), 0);

        let unknown = track("unknown", "wifiskeleton");
        assert!(finder.find(&mut client, &unknown)?.is_empty());
        assert!(folder
            .path()
            .join(miss_name(&cache_name(&unknown)))
            .exists());

        // A picture chosen by hand works for a song nobody knows.
        let picture = folder.path().join("mine.png");
        std::fs::write(&picture, png(10))?;
        choose(folder.path(), &unknown, &picture)?;
        assert!(saved(&cache_name(&unknown)).is_some());
        assert!(choose(folder.path(), &unknown, &folder.path().join("none.png")).is_err());
        Ok(())
    }
}
