// Keeps a console window from opening next to the app.
#![windows_subsystem = "windows"]

fn main() {
    let result = if std::env::args().any(|argument| argument == "--install") {
        rustify::install::run()
    } else {
        rustify::app::run()
    };
    if let Err(error) = result {
        rustify::window::show_error(&format!("{error:#}"));
        std::process::exit(1);
    }
}
