// Keeps a console window from opening next to the app.
#![windows_subsystem = "windows"]

fn main() {
    let asked = |for_what: &str| std::env::args().any(|argument| argument == for_what);
    if asked(rustify::sync::ARGUMENT) {
        // Nobody sees this process, so whoever started it deals with its errors.
        std::process::exit(rustify::sync::serve().is_err() as i32);
    }
    let result = if asked("--install") {
        rustify::install::run()
    } else {
        rustify::app::run()
    };
    if let Err(error) = result {
        rustify::window::show_error(&format!("{error:#}"));
        std::process::exit(1);
    }
}
