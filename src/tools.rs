//! Fetches yt-dlp and its JavaScript engine, and keeps them up to date. Both come straight from
//! their makers' GitHub releases and are checked against the published checksums.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use crate::{data_dir, hear, online, sync, ytdlp};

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

/// A part of what listens to songs. Always the same version, so its checksum is known.
struct Part {
    address: &'static str,
    sum: &'static str,
    /// In bytes, to show how far the download is.
    size: u64,
    /// The files needed from it, each with the folders it is in.
    files: &'static [&'static str],
}

/// Runs the speech model. Microsoft puts the same file into its Python package, which is a
/// fifth the size of its other downloads.
const RUNTIME: Part = Part {
    address: "https://files.pythonhosted.org/packages/c0/b4/569d298f9fc4d286c11c45e85d9ffa9e877af12ace98af8cab52396e8f46/onnxruntime-1.23.2-cp312-cp312-win_amd64.whl",
    sum: "25de5214923ce941a3523739d34a520aac30f21e631de53bba9174dc9c004435",
    size: 13_470_528,
    files: &["onnxruntime/capi/onnxruntime.dll"],
};

/// NVIDIA's and Suno's speech model, made smaller by the sherpa-onnx project.
const MODEL: Part = Part {
    address: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8.tar.bz2",
    sum: "17f945007b52ccd8b7200ffc7c5652e9e8e961dfdf479cefcabd06cf5703630b",
    size: 104_337_827,
    files: &[sync::PIECES, hear::MODEL],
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

fn listener_folder() -> Result<PathBuf> {
    Ok(data_dir()?.join("tools").join("listener"))
}

/// The folder with what listens to songs, if it was fetched before.
pub fn listener() -> Option<PathBuf> {
    let folder = listener_folder().ok()?;
    let parts = [hear::LIBRARY, sync::PIECES, hear::MODEL];
    let whole = parts.iter().all(|file| folder.join(file).is_file());
    whole.then_some(folder)
}

/// The same, fetching it first if needed. `progress` runs from 0 to 1.
pub fn get_listener(mut progress: impl FnMut(f32)) -> Result<PathBuf> {
    let _busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(folder) = listener() {
        return Ok(folder);
    }
    let folder = listener_folder()?;
    std::fs::create_dir_all(&folder)?;
    let total = (RUNTIME.size + MODEL.size) as f32;
    let mut before = 0;
    for part in [&RUNTIME, &MODEL] {
        let download = folder.join("download.part");
        let step = |bytes: u64| progress((before + bytes) as f32 / total);
        let result = fetch_to(part.address, &download, part.sum, step)
            .and_then(|()| part.unpack(&download, &folder));
        let _ = std::fs::remove_file(&download);
        result?;
        before += part.size;
    }
    listener().context("the download did not contain it")
}

impl Part {
    fn unpack(&self, archive: &Path, folder: &Path) -> Result<()> {
        let name = |file: &str| file.rsplit('/').next().unwrap_or_default().to_string();
        if !self.address.ends_with(".bz2") {
            for file in self.files {
                unpack(archive, folder, file)?;
                let own = folder.join(name(file));
                std::fs::rename(folder.join(file), own)?;
                if let Some((top, _)) = file.split_once('/') {
                    let _ = std::fs::remove_dir_all(folder.join(top));
                }
            }
            return Ok(());
        }
        let file = std::io::BufReader::new(std::fs::File::open(archive)?);
        let mut reader = bzip2::read::BzDecoder::new(file);
        let mut left = self.files.len();
        // A tar file is a row of files, each after a block that says its name and size.
        let mut block = [0u8; 512];
        while left > 0 {
            reader.read_exact(&mut block)?;
            let text = |range: std::ops::Range<usize>| {
                let text = String::from_utf8_lossy(&block[range]).into_owned();
                text.split('\0')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            };
            let size = u64::from_str_radix(&text(124..136), 8).context("a damaged archive")?;
            let file = name(&text(0..100));
            let mut content = reader.by_ref().take(size);
            if self.files.contains(&file.as_str()) {
                // Under another name until it is whole.
                let part = folder.join(format!("{file}.part"));
                std::io::copy(&mut content, &mut std::fs::File::create(&part)?)?;
                std::fs::rename(part, folder.join(file))?;
                left -= 1;
            } else {
                std::io::copy(&mut content, &mut std::io::sink())?;
            }
            let padding = size.next_multiple_of(512) - size;
            std::io::copy(&mut reader.by_ref().take(padding), &mut std::io::sink())?;
        }
        Ok(())
    }
}

/// Downloads a file and makes sure it is the right one. `progress` gets the bytes so far.
fn fetch_to(address: &str, to: &Path, wanted: &str, mut progress: impl FnMut(u64)) -> Result<()> {
    let mut reader = online::big_file(address)?;
    let mut file = std::fs::File::create(to)?;
    let mut hash = Sha256::new();
    let mut block = vec![0; 64 * 1024];
    let mut bytes = 0;
    loop {
        let read = reader.read(&mut block)?;
        if read == 0 {
            break;
        }
        hash.update(&block[..read]);
        file.write_all(&block[..read])?;
        bytes += read as u64;
        progress(bytes);
    }
    file.sync_all()?;
    let found: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    ensure!(found == wanted, "the download is damaged");
    Ok(())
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
        let address = format!("{}/{}", self.page, self.file);
        let result = fetch_to(&address, &download, &wanted, |_| ()).and_then(|()| {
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
