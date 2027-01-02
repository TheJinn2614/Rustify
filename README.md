# Rustify

A lightweight, glassy music player for Windows, written in Rust. It plays the music on your own
drives, in one small process.

![Lyrics lighting up word by word next to the cover](assets/lyrics.jpg)

> **Work in progress.** Everything below works, but it is new, so expect bugs and changes.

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
- Lyrics that follow the song, looked up for you
- Twelve themes, one of them clear glass in the colours of whatever is playing, with sliders for blur, transparency and colour, and Spicetify colour schemes can be imported
- Even volume, crossfade, a ten-band equalizer and a sleep timer
- Missing covers looked up online
- Search and downloads from SoundCloud and YouTube
- Playlist import from Spotify
- Your song on your Discord profile, if you want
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

### Cover screen and lyrics

![The cover screen](assets/cover-screen.jpg)

The two buttons left of the queue button open the cover screen and the lyrics. The controls fade away
when the mouse rests. A setting keeps the background still.

Lyrics come from the song's file or an `.lrc` file next to it, and otherwise from
[LRCLIB](https://lrclib.net), a free library. They are only shown if they surely belong to the song. Click
a line to jump to it, or scroll to read ahead. If there are none, *Find on Genius* opens the song in your
browser. Copy the whole page there (`Ctrl+A`, `Ctrl+C`) and Rustify picks out the lyrics and keeps them. The
clipboard is only looked at after you press that button, for five minutes at most.

Lyrics without times, such as those from Genius, can be synced: press *Sync to the song* below them and Rustify
listens to the song and times every word. The first time it downloads a small speech model (118 MB in all).
After that it happens by itself. It runs on your PC in a separate process that ends when it is done. It only
understands English, and leaves the lyrics alone if it can't make them out, which happens with very distorted vocals.

### Sound

<img src="assets/sound.jpg" width="320" alt="The equalizer, crossfade and even volume">

The button next to the volume opens all of this.

- **Equalizer:** drag the points, or pick a preset and save your own. Boosting a band turns everything down just
  enough not to distort. A playlist, album or artist can have a sound of its own while it plays.
- **Crossfade:** up to 12 seconds. It skips the silence some songs end with, and leaves albums alone that play in
  order.
- **Even volume:** every song is measured once in the background and then played equally loud. It only turns
  songs up or down as a whole and never so far that they distort, so a few quiet ones with loud peaks stay a
  little quieter. Your files aren't changed.
- **Sleep timer:** fades the music out after a while, or stops at the end of the song.

### Playlists

Drag songs to reorder them, several at once if you select them first. This works while the playlist is in its
original order and not being searched.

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
- Discord is off until you turn it on in the settings. Rustify then tells the Discord app on your PC what is
  playing, and looks for the song's cover online so Discord can show it.
- Besides what you ask for, it goes online to look up covers and lyrics, and to see if there is a newer version.
  Each can be turned off in the settings. It also keeps yt-dlp up to date.
- Settings, themes, covers, lyrics and the library live in `%LOCALAPPDATA%\Rustify`.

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
| `src/deck.rs`, `src/loudness.rs`, `src/equalizer.rs`, `src/resample.rs` | Crossfade, even volume and the equalizer |
| `src/discord.rs` | The song on Discord |
| `src/scanner.rs`, `src/db.rs` | Library |
| `src/covers.rs`, `src/online.rs` | Covers, from the files or from the internet |
| `src/lyrics.rs`, `src/genius.rs` | Lyrics, and finding them on a copied Genius page |
| `src/sync.rs`, `src/hear.rs` | Working out when each word is sung |
| `src/stage.rs`, `src/backdrop.rs` | The cover screen's pictures and the blurred background |
| `src/ytdlp.rs`, `src/download.rs`, `src/remux.rs` | Online search and downloads |
| `src/tools.rs` | Fetches yt-dlp, Deno and the speech model |
| `src/import.rs` | Playlists from Spotify |
| `src/theme.rs`, `src/settings.rs` | Themes and settings |
| `installer/`, `.github/workflows/` | The setup file, which GitHub builds |

To release a version, set it in `Cargo.toml`, run `cargo check`, describe it in `installer/notes.md`, commit,
and push a tag such as `v0.7.0`. GitHub then puts the setup file on a draft release.

## License and credits

Rustify is under the [MIT license](LICENSE). It is a personal project and has nothing to do with Spotify,
SoundCloud or YouTube.

Interface made with [Slint](https://slint.dev), which has its own license. Icons by
[Lucide](https://lucide.dev) (ISC), font [Inter](https://rsms.me/inter/) (OFL).

Syncing lyrics uses NVIDIA's and Suno's [parakeet-tdt_ctc-110m](https://huggingface.co/nvidia/parakeet-tdt_ctc-110m)
([CC BY 4.0](https://creativecommons.org/licenses/by/4.0/)), converted and made smaller by
[sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx), and Microsoft's [ONNX Runtime](https://onnxruntime.ai) (MIT).
Rustify downloads both when they are first needed.
