# Rustify

A lightweight, glassy music player for Windows, written in Rust. It plays the music on your own
drives, in one small process.

> **Work in progress.** Everything below works, but it is new, so expect bugs and changes. Lyrics, an
> equalizer and crossfade are planned.

## RAM use

| | RAM |
|---|---|
| Maximised on the cover screen, song playing, all animations on | 48 MB |
| Minimised, song playing | 1.8 MB |

Measured on one Windows PC with version 0.6.0. When minimised, Rustify hands the memory it isn't using
back to Windows, and takes it again when you open it.

## Features

- Playlists, liked songs, artists, albums and a queue you can rearrange
- Search and sorting in every list
- A full-window cover screen that moves with the music
- Eleven themes, with sliders for blur, transparency and colour, and Spicetify colour schemes can be imported
- Missing covers looked up online
- Search and downloads from SoundCloud and YouTube
- Playlist import from Spotify
- Media keys that work from anywhere

## Install

Download [Rustify-Setup.exe](https://github.com/TheJinn2614/rustify/releases/latest/download/Rustify-Setup.exe)
and run it. It works on 64-bit Windows 10 and 11 and needs no admin rights.

Windows may say it protected your PC, because the setup file isn't signed (a certificate costs money every
year). Choose *More info*, then *Run anyway*. If you would rather not, [build it yourself](#building-it-yourself).

When it opens, add the folder your music is in. To update, run the newest setup file. To remove it,
use *Installed apps* in Windows' settings. It asks whether to keep your playlists.

## Using it

### Keys

| Key | What it does |
|---|---|
| `Space` | Play or pause |
| `Left` / `Right` | Seek |
| `Ctrl`+`Left` / `Ctrl`+`Right` | Previous or next song |
| `Ctrl`+`F` | Search in the open list |
| `Ctrl`+`K` | Search the whole library |
| `Ctrl`+`A` | Select every song in the list |
| `F` or `F11` | Full screen, on the cover screen |
| `Esc` | Close the cover screen or a search |

`Ctrl`+click and `Shift`+click select several songs. Right-click a song, playlist, artist or album for
its menu. Each entry shows the key that picks it, such as `Q` for *Add to queue*.

### Cover screen

The first button left of the queue button opens it. The controls fade away when the mouse rests. The
second button opens the lyrics view, which is still empty. A setting keeps the background still.

### Downloads

Type in the search box and press Enter to search SoundCloud and YouTube, or paste a link to a song or
playlist from there. Downloads go into your music folder in the quality the site offers, with title,
artist and cover. Rustify fetches [yt-dlp](https://github.com/yt-dlp/yt-dlp) and
[Deno](https://deno.com) for this by itself and keeps yt-dlp up to date.

Only download what you have the right to, and mind the terms of the site it comes from.

### Import from Spotify

Save a playlist as CSV with [Exportify](https://exportify.app), then choose *Import from Spotify* in the
sidebar. Songs you already have go straight into the new playlist. The rest are downloaded only if the
artist (or YouTube on their behalf) posted them with the same title and length. Anything less certain is
listed for you to choose from.

### Themes

A theme is a small `.toml` file in `%LOCALAPPDATA%\Rustify\themes`. *Save current look* in the settings
makes one to start from, and edits to the active theme show up as soon as the file is saved.

## Good to know

- Music you already have is only ever read. Downloads are added next to it and never replace a file.
- Drives are recognised by their serial number, so a changed drive letter doesn't matter.
- Songs on an unplugged drive stay in the library. Songs whose file was deleted come back if it does.
- The current and next song are held in RAM, still compressed, so a sleeping drive causes no gaps.
- Settings, themes, covers and the library live in `%LOCALAPPDATA%\Rustify`.

## Building it yourself

You need [Rust](https://rustup.rs) 1.95 or newer and the Visual Studio C++ build tools ("Desktop
development with C++").

```powershell
git clone https://github.com/TheJinn2614/rustify.git
cd rustify
cargo run --release -- --install            # build it and add it to the Start menu
cargo run --release                         # open it without installing
cargo run --release --no-default-features   # without the glass renderer, for a faster build
cargo test

cargo run --release --bin rustify-cli -- scan "D:\Music"     # the command line version
cargo run --release --bin rustify-cli -- play daft punk
```

| Where | What |
|---|---|
| `ui/` | The interface, in Slint |
| `src/app.rs`, `src/app/` | Connects the interface to everything else |
| `src/player.rs`, `src/decoder.rs`, `src/output.rs` | Playback |
| `src/scanner.rs`, `src/db.rs` | Library |
| `src/covers.rs`, `src/online.rs` | Covers, from the files or from the internet |
| `src/stage.rs`, `src/backdrop.rs` | The cover screen's pictures and the blurred background |
| `src/ytdlp.rs`, `src/download.rs`, `src/remux.rs` | Online search and downloads |
| `src/tools.rs` | Fetches yt-dlp and Deno |
| `src/import.rs` | Playlists from Spotify |
| `src/theme.rs`, `src/settings.rs` | Themes and settings |
| `installer/`, `.github/workflows/` | The setup file, which GitHub builds |

To release a version, set it in `Cargo.toml`, run `cargo check`, describe it in `installer/notes.md`, commit,
and push a tag such as `v0.6.0`. GitHub then puts the setup file on a draft release.

## License and credits

Rustify is under the [MIT license](LICENSE). It is a personal project and has nothing to do with Spotify,
SoundCloud or YouTube.

Interface made with [Slint](https://slint.dev), which has its own license. Icons by
[Lucide](https://lucide.dev) (ISC), font [Inter](https://rsms.me/inter/) (OFL).
