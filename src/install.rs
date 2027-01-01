//! Puts the app where programs belong, with a Start menu shortcut. Needs no admin rights.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use windows::core::{Interface, HSTRING, PWSTR};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{IShellLinkW, SHStrDupW, ShellLink};

use crate::window;

/// Copies this program into place, adds the shortcut and starts the installed copy.
pub fn run() -> Result<()> {
    if window::is_running() {
        bail!("Rustify is open. Close it first, then run this again.");
    }
    let folder = environment("LOCALAPPDATA")?
        .join("Programs")
        .join("Rustify");
    std::fs::create_dir_all(&folder)?;
    let program = folder.join("rustify.exe");
    let this = std::env::current_exe()?;
    if this != program {
        std::fs::copy(&this, &program)
            .with_context(|| format!("could not write {}", program.display()))?;
    }

    let menu = environment("APPDATA")?.join(r"Microsoft\Windows\Start Menu\Programs");
    create_shortcut(&program, &menu.join("Rustify.lnk"))
        .context("could not add Rustify to the Start menu")?;
    std::process::Command::new(&program)
        .spawn()
        .context("could not start the installed app")?;
    Ok(())
}

fn environment(name: &str) -> Result<PathBuf> {
    let value = std::env::var_os(name).with_context(|| format!("{name} is not set"))?;
    Ok(value.into())
}

fn create_shortcut(program: &Path, shortcut: &Path) -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(program))?;
        link.SetDescription(&HSTRING::from("Music player"))?;

        // Ties the running app to its shortcut, so Windows knows its name and icon.
        let store: IPropertyStore = link.cast()?;
        store.SetValue(&PKEY_AppUserModel_ID, &text(SHStrDupW(window::APP_ID)?))?;
        store.Commit()?;

        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(shortcut), true)?;
    }
    Ok(())
}

/// Takes over the string, which is freed along with the value.
fn text(value: PWSTR) -> PROPVARIANT {
    PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_LPWSTR,
                Anonymous: PROPVARIANT_0_0_0 { pwszVal: value },
                ..Default::default()
            }),
        },
    }
}
