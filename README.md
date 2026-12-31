# rustify

A lightweight local music player for Windows, written in Rust.

**Status: Step 1.** Scans music folders into a SQLite library. No playback or UI yet.

## Setup

Needs [Rust](https://rustup.rs) 1.89 or newer and the Visual Studio C++ build tools
("Desktop development with C++").

## Usage

Double-click `check.cmd` to test, build and scan `D:\Music` in one go. It installs Rust if needed
and saves the results to `tmp\report.txt`. Or run the pieces yourself:

```powershell
cargo run --release -- scan "D:\Music"   # index a folder; run again to pick up changes
cargo run --release -- list              # show tracks
cargo run --release -- list daft punk    # search title, artist, album and file name
cargo run --release -- stats             # library summary
cargo test
```

The library is stored in `%LOCALAPPDATA%\Rustify\library.db`. Use `--db <file>` for another one.

## How it behaves

- Music files are only ever read. Nothing is moved, renamed or edited.
- Drives are recognised by volume serial, so a changed drive letter doesn't matter.
- Tracks on an unplugged drive show as offline and stay in the library.
- Tracks whose file was deleted are marked missing, and come back if the file does.
