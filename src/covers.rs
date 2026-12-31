//! Finds covers and paints backdrops on a background thread. Covers are kept on disk as small
//! JPEGs, so the music drive is only needed the first time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageReader, RgbImage};
use slint::{Rgb8Pixel, SharedPixelBuffer};

use crate::db::Track;
use crate::theme::{Look, Rgb, Theme};
use crate::{backdrop, tags, volume};

/// Side of the covers kept on disk.
const LARGE: u32 = 360;
const SMALL: u32 = 84;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Size {
    /// For rows in lists.
    Small,
    /// For cards and the current song.
    Large,
}

pub struct Backdrop {
    pub picture: SharedPixelBuffer<Rgb8Pixel>,
    pub accent: Option<Rgb>,
    pub top: Rgb,
}

pub enum Done {
    Cover(i64, Size, Option<SharedPixelBuffer<Rgb8Pixel>>),
    Backdrop(Backdrop),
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
    covers: Vec<(Track, Size)>,
    /// Only the latest one matters while a slider is being dragged.
    backdrop: Option<BackdropJob>,
    quit: bool,
}

pub struct Covers {
    jobs: Arc<(Mutex<Jobs>, Condvar)>,
}

impl Covers {
    /// `done` runs on the background thread.
    pub fn new(folder: PathBuf, done: impl Fn(Done) + Send + 'static) -> Self {
        let jobs = Arc::new((Mutex::new(Jobs::default()), Condvar::new()));
        let worker = Worker {
            jobs: jobs.clone(),
            folder,
            drives: HashMap::new(),
            drives_checked: None,
            picture: None,
        };
        std::thread::spawn(move || worker.run(done));
        Self { jobs }
    }

    pub fn request(&self, track: Track, size: Size) {
        self.add(|jobs| jobs.covers.push((track, size)));
    }

    pub fn paint(&self, job: BackdropJob) {
        self.add(|jobs| jobs.backdrop = Some(job));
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
    drives: HashMap<String, PathBuf>,
    drives_checked: Option<Instant>,
    /// The last background picture, so dragging a slider doesn't decode it over and over.
    picture: Option<(PathBuf, RgbImage)>,
}

impl Worker {
    fn run(mut self, done: impl Fn(Done)) {
        let _ = std::fs::create_dir_all(&self.folder);
        loop {
            let (backdrop, cover) = {
                let (lock, wake) = &*self.jobs;
                let mut jobs = wake
                    .wait_while(lock.lock().unwrap(), |jobs| {
                        !jobs.quit && jobs.backdrop.is_none() && jobs.covers.is_empty()
                    })
                    .unwrap();
                if jobs.quit {
                    return;
                }
                match jobs.backdrop.take() {
                    Some(backdrop) => (Some(backdrop), None),
                    None => (None, jobs.covers.pop()),
                }
            };
            if let Some(job) = backdrop {
                done(Done::Backdrop(self.paint(job)));
            }
            if let Some((track, size)) = cover {
                let cover = self.cover(&track).map(|cover| match size {
                    Size::Large => cover,
                    Size::Small => {
                        image::imageops::resize(&cover, SMALL, SMALL, FilterType::Triangle)
                    }
                });
                done(Done::Cover(track.id, size, cover.as_ref().map(to_buffer)));
            }
        }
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

    /// From the disk cache, or else from the song itself.
    fn cover(&mut self, track: &Track) -> Option<RgbImage> {
        let cached = self.folder.join(cache_name(track));
        if let Ok(reader) = ImageReader::open(&cached) {
            // An empty file means the song has no cover.
            return decode(reader);
        }

        let path = self.drive(&track.volume)?.join(&track.rel_path);
        if !path.exists() {
            return None;
        }
        let cover = tags::cover(&path)
            .and_then(|bytes| decode(ImageReader::new(std::io::Cursor::new(bytes))))
            .or_else(|| folder_cover(path.parent()?))
            .map(square);
        let mut file = Vec::new();
        if let Some(cover) = &cover {
            let _ = JpegEncoder::new_with_quality(&mut file, 88).encode_image(cover);
        }
        let _ = std::fs::write(&cached, file);
        cover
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
    let side = cover.width().min(cover.height());
    let left = (cover.width() - side) / 2;
    let top = (cover.height() - side) / 2;
    let cropped = image::imageops::crop_imm(&cover, left, top, side, side).to_image();
    if side <= LARGE {
        cropped
    } else {
        image::imageops::resize(&cropped, LARGE, LARGE, FilterType::CatmullRom)
    }
}

fn to_buffer(picture: &RgbImage) -> SharedPixelBuffer<Rgb8Pixel> {
    SharedPixelBuffer::clone_from_slice(picture.as_raw(), picture.width(), picture.height())
}

/// Names a cover after its song's file and modification time, so new tags get a new cover.
fn cache_name(track: &Track) -> String {
    // FNV-1a, because the standard hasher may change between Rust versions.
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mtime = track.mtime.to_le_bytes();
    let parts = [track.volume.as_bytes(), track.rel_path.as_bytes(), &mtime];
    for byte in parts.into_iter().flatten() {
        hash = (hash ^ *byte as u64).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}.jpg")
}
