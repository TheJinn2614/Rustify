# rustify

A lightweight local music player for Windows, written in Rust.

**Status.** Library, playback, queue, search, likes, playlists, themes, media keys, online covers
and downloads from SoundCloud and YouTube.

## Setup

Needs [Rust](https://rustup.rs) 1.95 or newer and the Visual Studio C++ build tools
("Desktop development with C++").

## Usage

```powershell
cargo run --release -- --install            # build it and add it to the Start menu
cargo run --release                         # just open it
cargo run --release --no-default-features   # without the glass renderer, for a faster build
cargo test
```

Installing copies the app to `%LOCALAPPDATA%\Programs\Rustify`. Run the same command to update it.

`check.cmd` tests, builds and scans `D:\Music` in one go, and saves the results to `tmp\report.txt`.

Media keys work from anywhere. In the app: `space` play or pause, left/right seek, `ctrl`+left/right previous or next, `ctrl`+`F` search.

Every list can be searched with the magnifying glass next to Shuffle or Ctrl+F, and sorted with the
button before it. Ctrl+K searches the whole library.

The two buttons left of the queue button open the cover screen and the lyrics (which are still to
come) over the whole window. F or F11 makes it full screen, Esc closes it, and the controls fade
away when the mouse rests. A switch in the settings keeps its background still.

There is also a command line version:

```powershell
cargo run --release --bin rustify-cli -- scan "D:\Music"
cargo run --release --bin rustify-cli -- play daft punk
```

Right-click a song, playlist, artist or album for its menu. Each entry shows the key that picks it,
such as `Q` for *Add to queue*.

Click, `ctrl`+click, `shift`+click and `ctrl`+`A` select songs, and the menu then works on all of them.

Drag songs in the queue to change their order. *Clear queue* stops the music after the current song.

Type in the search box and press Enter to search SoundCloud and YouTube as well, or paste a link to a
song or playlist from there. Downloads go into the music folder in the quality the site offers, with
title, artist and cover. Rustify fetches yt-dlp and Deno for this by itself, into
`%LOCALAPPDATA%\Rustify\tools`, and keeps them up to date.

*Import from Spotify* in the sidebar takes a playlist saved as CSV with [Exportify](https://exportify.app).
Songs already in the library go straight into the new playlist. The rest are downloaded only if the artist
(or YouTube on their behalf) posted them with the same title and length. Anything less certain is listed
to choose from.

## Themes

A theme is a small `.toml` file in `%LOCALAPPDATA%\Rustify\themes`. *Save current look* in the settings
makes one to start from. Edits to the active theme show up as soon as the file is saved. Spicetify's
`color.ini` files can be imported too.

## Where things are

| Folder | What |
|---|---|
| `ui/` | The interface, in Slint |
| `src/app.rs`, `src/app/` | Connects the interface to everything else |
| `src/player.rs` | Playback engine, on its own thread |
| `src/covers.rs`, `src/online.rs` | Covers, from the files or from the internet |
| `src/ytdlp.rs`, `src/download.rs`, `src/remux.rs` | Online search, and downloads into the library |
| `src/import.rs`, `src/app/import.rs` | Playlists from Spotify |
| `src/tools.rs` | Fetches and updates yt-dlp and Deno |
| `src/backdrop.rs` | The blurred background |
| `src/media.rs` | Media keys and the song in Windows' media controls |
| `src/install.rs` | Start menu shortcut |
| `src/theme.rs`, `src/settings.rs` | Themes and settings |
| `src/scanner.rs`, `src/db.rs` | Library |

Settings, themes, covers and the library live in `%LOCALAPPDATA%\Rustify`.

## How it behaves

- Music you already have is only ever read. Downloads are added next to it, and never replace a file.
- Drives are recognised by volume serial, so a changed drive letter doesn't matter.
- Tracks on an unplugged drive show as offline and stay in the library.
- Tracks whose file was deleted are marked missing, and come back if the file does.
- The current and next song are held in RAM, still compressed, so a sleeping drive causes no gaps.
- Playback follows the default sound device when it changes.

## Credits

Interface made with [Slint](https://slint.dev). Icons by [Lucide](https://lucide.dev) (ISC), font
[Inter](https://rsms.me/inter/) (OFL).
