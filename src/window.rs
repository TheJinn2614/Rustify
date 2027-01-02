//! Bits of Windows that the UI toolkit leaves alone: the title bar, the clock, and making sure
//! only one copy of the app runs.

use std::sync::OnceLock;

use anyhow::{Context, Result};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HGLOBAL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWINDOWATTRIBUTE,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Shell::{SetCurrentProcessExplicitAppUserModelID, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, FindWindowW, GetCursorPos,
    GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, MessageBoxW, PostMessageW,
    RegisterClassW, SetForegroundWindow, MB_ICONERROR, MB_OK, SW_SHOWNORMAL, WINDOW_EX_STYLE,
    WM_APP, WM_CLOSE, WM_ENDSESSION, WNDCLASSW, WS_OVERLAPPED,
};

use crate::genius::Copied;
use crate::theme::Rgb;

/// How Windows tells the app apart. The Start menu shortcut carries the same one.
pub const APP_ID: PCWSTR = w!("TheJinn2614.Rustify");

const CONTROL_CLASS: PCWSTR = w!("RustifyControl");
const WM_SHOW_APP: u32 = WM_APP + 1;

static ON_SHOW: OnceLock<fn()> = OnceLock::new();
static ON_QUIT: OnceLock<fn()> = OnceLock::new();

/// Makes Windows show "Rustify" and its icon in places like the media controls.
pub fn name_process() {
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(APP_ID) };
}

/// If the app is already running, brings that one to the front and returns true.
pub fn show_running_app() -> bool {
    let Some(control) = running_app() else {
        return false;
    };
    let mut process = 0;
    unsafe {
        GetWindowThreadProcessId(control, Some(&mut process));
        // Only the program the user just started may hand over the foreground.
        let _ = AllowSetForegroundWindow(process);
        PostMessageW(Some(control), WM_SHOW_APP, WPARAM(0), LPARAM(0)).is_ok()
    }
}

pub fn is_running() -> bool {
    running_app().is_some()
}

fn running_app() -> Option<HWND> {
    unsafe { FindWindowW(CONTROL_CLASS, None) }.ok()
}

/// Creates a hidden window that outlives the visible one, for other copies of the app to find
/// and for the media controls to belong to.
pub fn create_control(on_show: fn(), on_quit: fn()) -> Result<HWND> {
    let _ = ON_SHOW.set(on_show);
    let _ = ON_QUIT.set(on_quit);
    unsafe {
        let module = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(handle_message),
            hInstance: module.into(),
            lpszClassName: CONTROL_CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CONTROL_CLASS,
            w!("Rustify"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module.into()),
            None,
        )
        .context("could not create the control window")
    }
}

extern "system" fn handle_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_SHOW_APP {
        if let Some(on_show) = ON_SHOW.get() {
            on_show();
        }
        return LRESULT(0);
    }
    // How Windows and installers ask programs without a console to go. The visible window only
    // hears about its own X, and may not even exist.
    if message == WM_CLOSE || message == WM_ENDSESSION && wparam.0 != 0 {
        if let Some(on_quit) = ON_QUIT.get() {
            on_quit();
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

fn native(window: &slint::Window) -> Option<HWND> {
    let handle = window.window_handle();
    match handle.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut _)),
        _ => None,
    }
}

pub fn bring_to_front(window: &slint::Window) {
    if let Some(hwnd) = native(window) {
        let _ = unsafe { SetForegroundWindow(hwnd) };
    }
}

/// Colours the title bar to blend into the app. Windows 10 only knows dark and light.
pub fn colour_title_bar(window: &slint::Window, bar: Rgb, text: Rgb) {
    let Some(hwnd) = native(window) else {
        return;
    };
    let colour = |Rgb([r, g, b]): Rgb| COLORREF(u32::from_le_bytes([r, g, b, 0]));
    let dark = i32::from(text.luminance() > 0.5);
    set(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark);
    set(hwnd, DWMWA_CAPTION_COLOR, &colour(bar));
    set(hwnd, DWMWA_TEXT_COLOR, &colour(text));
}

fn set<T>(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: &T) {
    let size = std::mem::size_of::<T>() as u32;
    // Fails on Windows versions without the attribute, which is fine.
    let _ = unsafe { DwmSetWindowAttribute(hwnd, attribute, (value as *const T).cast(), size) };
}

/// Whether the user is working in this window.
pub fn is_in_front(window: &slint::Window) -> bool {
    native(window).is_some_and(|hwnd| unsafe { GetForegroundWindow() } == hwnd)
}

/// Where the mouse is while it is over the window.
pub fn pointer_over(window: &slint::Window) -> Option<(i32, i32)> {
    let hwnd = native(window)?;
    let (mut point, mut area) = (POINT::default(), RECT::default());
    unsafe {
        GetCursorPos(&mut point).ok()?;
        GetWindowRect(hwnd, &mut area).ok()?;
    }
    let inside =
        (area.left..area.right).contains(&point.x) && (area.top..area.bottom).contains(&point.y);
    inside.then_some((point.x, point.y))
}

/// Keeps the screen from turning off, as video players do. Has to be undone.
pub fn keep_screen_on(on: bool) {
    let wanted = if on {
        ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    unsafe { SetThreadExecutionState(wanted) };
}

/// Opens a web page in the user's browser.
pub fn open_page(address: &str) {
    if address.starts_with("https://") {
        let address = HSTRING::from(address);
        unsafe { ShellExecuteW(None, w!("open"), &address, None, None, SW_SHOWNORMAL) };
    }
}

/// Changes whenever something is copied, without looking at what it is.
pub fn clipboard_count() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// The text in the clipboard. None if another program is using it right now, and empty if there
/// is no text or its owner, such as a password manager, doesn't want it to be read.
pub fn clipboard() -> Option<Copied> {
    /// CF_UNICODETEXT, a number that can't change.
    const TEXT: u32 = 13;
    unsafe {
        let secret = w!("ExcludeClipboardContentFromMonitorProcessing");
        let secret = RegisterClipboardFormatW(secret);
        let html = RegisterClipboardFormatW(w!("HTML Format"));
        OpenClipboard(None).ok()?;
        let mut copied = Copied::default();
        if IsClipboardFormatAvailable(secret).is_err() {
            let text = clipboard_bytes(TEXT).unwrap_or_default();
            let text = text
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]));
            let text: Vec<u16> = text.take_while(|&unit| unit != 0).collect();
            copied.text = String::from_utf16_lossy(&text);
            // Browsers put the address into a few lines before the page itself.
            let html = clipboard_bytes(html).unwrap_or_default();
            let head = String::from_utf8_lossy(&html[..html.len().min(4096)]).into_owned();
            let mut lines = head.lines();
            let address = lines.find_map(|line| line.strip_prefix("SourceURL:"));
            copied.address = address.map(|address| address.trim().into());
        }
        let _ = CloseClipboard();
        Some(copied)
    }
}

/// The clipboard has to be open.
unsafe fn clipboard_bytes(format: u32) -> Option<Vec<u8>> {
    /// No page of lyrics comes near this.
    const LIMIT: usize = 8 << 20;
    let memory = HGLOBAL(GetClipboardData(format).ok()?.0);
    let start = GlobalLock(memory) as *const u8;
    if start.is_null() {
        return None;
    }
    let size = GlobalSize(memory);
    let bytes = (size <= LIMIT).then(|| std::slice::from_raw_parts(start, size).to_vec());
    let _ = GlobalUnlock(memory);
    bytes
}

pub fn show_error(message: &str) {
    let (message, title) = (HSTRING::from(message), HSTRING::from("Rustify"));
    unsafe { MessageBoxW(None, &message, &title, MB_OK | MB_ICONERROR) };
}

pub fn local_hour() -> u16 {
    unsafe { GetLocalTime() }.wHour
}
