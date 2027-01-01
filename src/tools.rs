//! Fetches yt-dlp and its JavaScript engine, and keeps them up to date. Both come straight from
//! their makers' GitHub releases and are checked against the published checksums.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use crate::{data_dir, online, ytdlp};

/// Sites change all the time, and yt-dlp follows within days.
const UPDATE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const ENGINE_LASTS: Duration = Duration::from_secs(120 * 24 * 60 * 60);

struct Tool {
    program: &'static str,
    /// What to download. The checksum is at the same place.
    file: &'static str,
    page: &'static str,
    sums: &'static str,
}

const YTDLP: Tool = Tool {
    program: if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    },
    file: "yt-dlp.exe",
    page: "https://github.com/yt-dlp/yt-dlp/releases/latest/download",
    sums: "SHA2-256SUMS",
};

/// YouTube hides its audio behind a puzzle that yt-dlp needs this to solve.
const DENO: Tool = Tool {
    program: if cfg!(windows) { "deno.exe" } else { "deno" },
    file: "deno-x86_64-pc-windows-msvc.zip",
    page: "https://github.com/denoland/deno/releases/latest/download",
    sums: "deno-x86_64-pc-windows-msvc.zip.sha256sum",
};

/// Held while anything is being fetched or replaced.
static BUSY: Mutex<()> = Mutex::new(());

pub fn ytdlp() -> Option<PathBuf> {
    YTDLP.find()
}

pub fn deno() -> Option<PathBuf> {
    DENO.find()
}

/// Returns yt-dlp, fetching it first if needed.
pub fn get_ytdlp() -> Result<PathBuf> {
    YTDLP.get().context("could not get yt-dlp")
}

/// The same for the JavaScript engine.
pub fn get_deno() -> Result<PathBuf> {
    DENO.get().context("could not get Deno")
}

/// Brings our own copies up to date, at most once a day. Meant for a background thread.
pub fn keep_fresh() {
    if YTDLP.own().is_none_or(|own| !own.is_file()) {
        let _ = YTDLP.fetch();
    } else {
        let _ = update_ytdlp(UPDATE_EVERY);
    }
    if let Some(own) = DENO.own().filter(|own| own.is_file()) {
        if age(&own).is_some_and(|age| age > ENGINE_LASTS) {
            let _ = DENO.fetch();
        }
    }
}

/// Lets our own yt-dlp update itself unless it checked within `every`. Returns whether it did.
pub fn update_ytdlp(every: Duration) -> Result<bool> {
    let _busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    let own = YTDLP.own().context("no folder for it")?;
    let mark = own.with_file_name("checked");
    if !own.is_file() || age(&mark).is_some_and(|age| age < every) {
        return Ok(false);
    }
    std::fs::write(&mark, "")?;
    let mut command = Command::new(&own);
    command.args(["--ignore-config", "-U"]);
    command.stdin(Stdio::null()).stdout(Stdio::null());
    command.stderr(Stdio::null());
    ytdlp::quietly(&mut command);
    Ok(command.status()?.success())
}

impl Tool {
    fn own(&self) -> Option<PathBuf> {
        Some(data_dir().ok()?.join("tools").join(self.program))
    }

    /// Our own copy, or else one the user installed. Looked up every time, since either can
    /// appear while the app is running.
    fn find(&self) -> Option<PathBuf> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        // A running app doesn't notice that winget changed the PATH.
        let links = std::env::var_os("LOCALAPPDATA")
            .map(|base| PathBuf::from(base).join(r"Microsoft\WinGet\Links"));
        let installed = std::env::split_paths(&path)
            .chain(links)
            .map(|folder| folder.join(self.program));
        self.own()
            .into_iter()
            .chain(installed)
            .find(|program| program.is_file())
    }

    fn get(&self) -> Result<PathBuf> {
        match self.find() {
            Some(program) => Ok(program),
            None => self.fetch(),
        }
    }

    fn fetch(&self) -> Result<PathBuf> {
        ensure!(cfg!(windows), "{} is not installed", self.program);
        let _busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
        let own = self.own().context("no folder for it")?;
        // Someone else may have fetched it while this waited.
        if age(&own).is_some_and(|age| age < UPDATE_EVERY) {
            return Ok(own);
        }
        let folder = own.parent().context("no folder for it")?;
        std::fs::create_dir_all(folder)?;

        let sums = online::text(&format!("{}/{}", self.page, self.sums))?;
        let wanted = checksum(&sums, self.file).context("no checksum for it")?;
        let download = folder.join(format!("{}.part", self.file));
        let result = self.download(&download, &wanted).and_then(|()| {
            if self.file.ends_with(".zip") {
                unpack(&download, folder, self.program)?;
            } else {
                let _ = std::fs::remove_file(&own);
                std::fs::rename(&download, &own)?;
            }
            Ok(())
        });
        let _ = std::fs::remove_file(&download);
        result?;
        ensure!(own.is_file(), "the download did not contain it");
        Ok(own)
    }

    fn download(&self, to: &Path, wanted: &str) -> Result<()> {
        let mut reader = online::big_file(&format!("{}/{}", self.page, self.file))?;
        let mut file = std::fs::File::create(to)?;
        let mut hash = Sha256::new();
        let mut block = vec![0; 64 * 1024];
        loop {
            let read = reader.read(&mut block)?;
            if read == 0 {
                break;
            }
            hash.update(&block[..read]);
            file.write_all(&block[..read])?;
        }
        file.sync_all()?;
        let found: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        ensure!(found == wanted, "the download is damaged");
        Ok(())
    }
}

/// Windows ships a tar that reads zip files.
fn unpack(archive: &Path, folder: &Path, program: &str) -> Result<()> {
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let mut command = Command::new(PathBuf::from(windows).join(r"System32\tar.exe"));
    command.arg("-xmf").arg(archive).arg("-C").arg(folder);
    command.arg(program).stdin(Stdio::null());
    command.stdout(Stdio::null()).stderr(Stdio::null());
    ytdlp::quietly(&mut command);
    ensure!(command.status()?.success(), "could not unpack it");
    Ok(())
}

/// Finds a file's SHA-256 in a list of them, or the only one in a file about one download.
fn checksum(sums: &str, file: &str) -> Option<String> {
    let in_line = |line: &str| {
        line.split_whitespace()
            .find(|word| word.len() == 64 && word.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_lowercase)
    };
    let named = |line: &&str| {
        line.split_whitespace()
            .any(|word| word.trim_start_matches('*') == file)
    };
    if let Some(sum) = sums.lines().filter(named).find_map(in_line) {
        return Some(sum);
    }
    let mut all = sums.lines().filter_map(in_line);
    all.next().filter(|_| all.next().is_none())
}

fn age(path: &Path) -> Option<Duration> {
    let changed = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(
        SystemTime::now()
            .duration_since(changed)
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_right_checksum() {
        let (a, b) = ("a".repeat(64), "B".repeat(64));
        let list = format!("{a}  yt-dlp_x86.exe\n{b}  yt-dlp.exe\n");
        assert_eq!(checksum(&list, "yt-dlp.exe"), Some(b.to_lowercase()));
        assert_eq!(checksum(&list, "other.exe"), None);
        let single = format!("Algorithm : SHA256\r\nHash      : {b}\r\nPath : D:\\deno.zip");
        assert_eq!(checksum(&single, "deno.zip"), Some(b.to_lowercase()));
    }
}
