//! Identifies drives by volume serial, so the library survives drive letter changes.

use std::collections::HashMap;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{
    GetLogicalDrives, GetVolumeInformationW, GetVolumePathNameW,
};
use windows::Win32::System::Diagnostics::Debug::{SetThreadErrorMode, SEM_FAILCRITICALERRORS};

pub struct Volume {
    /// Volume serial as eight hex digits. Stays the same until the drive is reformatted.
    pub serial: String,
    pub label: String,
    /// Where the volume is mounted right now, e.g. `\\?\D:\`.
    pub mount: PathBuf,
}

/// Finds the volume holding `path`, which must be a canonical path.
pub fn of_path(path: &Path) -> Result<Volume> {
    let wide = to_wide(path);
    let mut buffer = vec![0u16; wide.len().max(261)];
    unsafe { GetVolumePathNameW(PCWSTR(wide.as_ptr()), &mut buffer) }
        .with_context(|| format!("could not find the drive of {}", display(path)))?;
    let mount = PathBuf::from(from_wide(&buffer));
    read(&mount).with_context(|| format!("could not identify drive {}", display(&mount)))
}

/// Maps the serial of every connected volume with a drive letter to its mount point.
pub fn online() -> HashMap<String, PathBuf> {
    // Without this, Windows can pop up "insert a disk" for empty card readers.
    let _ = unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, None) };
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .filter_map(|i| read(Path::new(&format!(r"\\?\{}:\", (b'A' + i) as char))).ok())
        .map(|volume| (volume.serial, volume.mount))
        .collect()
}

/// The path as people write it, without the `\\?\` prefix.
pub fn display(path: &Path) -> String {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_string(),
    }
}

fn read(mount: &Path) -> windows::core::Result<Volume> {
    let wide = to_wide(mount);
    let mut label = [0u16; 261];
    let mut serial = 0u32;
    unsafe {
        GetVolumeInformationW(
            PCWSTR(wide.as_ptr()),
            Some(&mut label),
            Some(&mut serial),
            None,
            None,
            None,
        )?;
    }
    Ok(Volume {
        serial: format!("{serial:08X}"),
        label: from_wide(&label).to_string_lossy().into_owned(),
        mount: mount.to_path_buf(),
    })
}

fn to_wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn from_wide(buffer: &[u16]) -> std::ffi::OsString {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    std::ffi::OsString::from_wide(&buffer[..end])
}
