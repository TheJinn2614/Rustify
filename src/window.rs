//! Bits of the native window that the UI toolkit leaves alone.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::HSTRING;
use windows::Win32::Foundation::{COLORREF, HWND};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWINDOWATTRIBUTE,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

use crate::theme::Rgb;

/// Colours the title bar to blend into the app. Windows 10 only knows dark and light.
pub fn colour_title_bar(window: &slint::Window, bar: Rgb, text: Rgb) {
    let handle = window.window_handle();
    let Ok(handle) = handle.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(handle.hwnd.get() as *mut _);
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

pub fn show_error(message: &str) {
    let (message, title) = (HSTRING::from(message), HSTRING::from("Rustify"));
    unsafe { MessageBoxW(None, &message, &title, MB_OK | MB_ICONERROR) };
}

pub fn local_hour() -> u16 {
    unsafe { GetLocalTime() }.wHour
}
