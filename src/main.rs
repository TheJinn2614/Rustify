// Keeps a console window from opening next to the app.
#![windows_subsystem = "windows"]

fn main() {
    if let Err(error) = rustify::app::run() {
        rustify::window::show_error(&format!("{error:#}"));
    }
}
