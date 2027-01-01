//! Walks a music folder and brings the library in line with it.

use std::collections::HashMap;
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::{ensure, Context, Result};
use walkdir::WalkDir;

use crate::db::{Library, NewTrack};
use crate::{tags, volume};

const EXTENSIONS: [&str; 8] = ["mp3", "flac", "opus", "ogg", "m4a", "aac", "wav", "oga"];

/// Files per transaction. An interrupted scan loses at most this much work.
const BATCH: usize = 200;

#[derive(Debug, Default)]
pub struct Report {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub missing: usize,
    pub incomplete: bool,
    pub warnings: Vec<String>,
}

pub fn scan(library: &mut Library, folder: &Path, progress: impl Fn(usize)) -> Result<Report> {
    let folder = folder
        .canonicalize()
        .with_context(|| format!("could not open folder {}", folder.display()))?;
    ensure!(
        folder.is_dir(),
        "{} is not a folder",
        volume::display(&folder)
    );

    let volume = volume::of_path(&folder)?;
    let volume_id = library.upsert_volume(&volume.serial, &volume.label)?;
    let folder_rel = relative(&folder, &volume.mount)?;
    library.add_root(volume_id, &folder_rel)?;

    // What is left in here after the walk no longer exists on disk.
    let mut known: HashMap<String, _> = library.known_files(volume_id, &folder_rel)?;
    let mut report = Report::default();
    let mut batch = Vec::with_capacity(BATCH);
    let mut seen = 0;

    for entry in WalkDir::new(&folder) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                report.incomplete = true;
                report.warnings.push(error.to_string());
                continue;
            }
        };
        let path = entry.path();
        if !entry.file_type().is_file() || !is_audio(path) {
            continue;
        }
        seen += 1;
        progress(seen);

        let track = (|| {
            let rel_path = relative(path, &volume.mount)?;
            let (size, mtime) = size_and_age(&entry.metadata()?)?;

            let old = known.remove(&rel_path);
            if old.as_ref().is_some_and(|old| old.is_current(size, mtime)) {
                return Ok(None);
            }
            let (meta, damage) = tags::read(path)?;
            Ok::<_, anyhow::Error>(Some((
                old.is_some(),
                damage,
                NewTrack {
                    rel_path,
                    size,
                    mtime,
                    meta,
                },
            )))
        })();

        match track {
            Ok(None) => report.unchanged += 1,
            Ok(Some((existed, damage, track))) => {
                if existed {
                    report.updated += 1;
                } else {
                    report.added += 1;
                }
                if let Some(error) = damage {
                    let path = volume::display(path);
                    report
                        .warnings
                        .push(format!("{path}: {error} (added by file name)"));
                }
                batch.push(track);
                if batch.len() == BATCH {
                    library.save_tracks(volume_id, &batch)?;
                    batch.clear();
                }
            }
            Err(error) => {
                report.incomplete = true;
                report
                    .warnings
                    .push(format!("{}: {error:#}", volume::display(path)));
            }
        }
    }
    library.save_tracks(volume_id, &batch)?;

    // If part of the folder was unreadable (or the drive was pulled mid-scan), files we
    // did not see may still be there.
    if !report.incomplete {
        let gone: Vec<i64> = known
            .values()
            .filter(|f| !f.missing)
            .map(|f| f.id)
            .collect();
        library.mark_missing(&gone)?;
        report.missing = gone.len();
    }
    Ok(report)
}

/// Adds one file inside an indexed folder, and returns its ID.
pub fn add_file(library: &mut Library, path: &Path) -> Result<i64> {
    let path = path.canonicalize()?;
    let volume = volume::of_path(&path)?;
    let volume_id = library.upsert_volume(&volume.serial, &volume.label)?;
    let rel_path = relative(&path, &volume.mount)?;
    let (size, mtime) = size_and_age(&path.metadata()?)?;
    let (meta, _) = tags::read(&path)?;
    let track = NewTrack {
        rel_path: rel_path.clone(),
        size,
        mtime,
        meta,
    };
    library.save_tracks(volume_id, &[track])?;
    library.track_at(volume_id, &rel_path)
}

fn size_and_age(info: &std::fs::Metadata) -> Result<(i64, i64)> {
    let age = info.modified()?.duration_since(UNIX_EPOCH);
    Ok((
        info.len() as i64,
        age.map_or(0, |age| age.as_millis() as i64),
    ))
}

pub fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

fn relative(path: &Path, mount: &Path) -> Result<String> {
    let rel = path.strip_prefix(mount)?;
    let rel = rel.to_str().context("file name is not valid Unicode")?;
    Ok(rel.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn wav(samples: u32) -> Vec<u8> {
        crate::decoder::tests::counting_wav(8000, samples)
    }

    fn counts(report: &Report) -> (usize, usize, usize, usize) {
        (
            report.added,
            report.updated,
            report.unchanged,
            report.missing,
        )
    }

    #[test]
    fn scan_tracks_changes_on_disk() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let music = dir.path().join("music");
        let sub = music.join("50% off_mix");
        fs::create_dir_all(&sub)?;
        fs::write(music.join("A - One.wav"), wav(8000))?;
        fs::write(sub.join("Щурците - Клетва.WAV"), wav(16000))?;
        fs::write(music.join("cover.jpg"), "not audio")?;

        let mut library = Library::open(&dir.path().join("test.db"))?;
        let mut run = |folder: &Path| scan(&mut library, folder, |_| ());

        assert_eq!(counts(&run(&music)?), (2, 0, 0, 0));
        assert_eq!(counts(&run(&music)?), (0, 0, 2, 0));

        // A changed file is read again.
        fs::write(music.join("A - One.wav"), wav(24000))?;
        assert_eq!(counts(&run(&music)?), (0, 1, 1, 0));

        // A deleted file is marked missing once, and restored when it returns.
        let away = dir.path().join("away.wav");
        fs::rename(music.join("A - One.wav"), &away)?;
        assert_eq!(counts(&run(&music)?), (0, 0, 1, 1));
        assert_eq!(counts(&run(&music)?), (0, 0, 1, 0));

        // Scanning a subfolder leaves the rest of the library alone.
        fs::rename(&away, music.join("A - One.wav"))?;
        assert_eq!(counts(&run(&music)?), (0, 1, 1, 0));
        assert_eq!(counts(&run(&sub)?), (0, 0, 1, 0));

        // A file added on its own is known to the next scan.
        fs::write(music.join("C - New.wav"), wav(800))?;
        let id = add_file(&mut library, &music.join("C - New.wav"))?;
        assert_eq!(id, add_file(&mut library, &music.join("C - New.wav"))?);
        fs::remove_file(music.join("C - New.wav"))?;
        let mut run = |folder: &Path| scan(&mut library, folder, |_| ());
        assert_eq!(counts(&run(&music)?), (0, 0, 2, 1));

        // A damaged file is still listed, under its file name.
        fs::write(music.join("B - Broken.mp3"), "garbage")?;
        let report = run(&music)?;
        assert_eq!(counts(&report), (1, 0, 2, 0));
        assert_eq!(report.warnings.len(), 1);

        // Search ignores case, for Cyrillic too, and needs every word to match.
        let find = |words: &[&str]| -> Result<Vec<String>> {
            let words: Vec<String> = words.iter().map(|w| w.to_string()).collect();
            Ok(library
                .search(&words, 10)?
                .0
                .into_iter()
                .map(|t| t.title)
                .collect())
        };
        assert_eq!(find(&["ЩУРЦИТЕ", "клет"])?, ["Клетва"]);
        assert_eq!(find(&["broken"])?, ["Broken"]);
        assert!(find(&["one", "broken"])?.is_empty());
        assert_eq!(library.stats()?.tracks, 3);
        Ok(())
    }
}
