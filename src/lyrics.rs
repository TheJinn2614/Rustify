//! Finds the words to a song: what the user pasted, then a file next to it or its tags, then
//! LRCLIB, a free library made for music players. What is found is kept.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use crate::db::Track;
use crate::online::{self, Words};
use crate::{covers, tags, volume};

/// People keep adding lyrics, so a miss is looked up again after this long.
const MISS_LASTS: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// A stretch without singing that is worth showing.
pub const BREAK: u32 = 6000;
/// Timed words only fit a recording of the same length.
const SAME_LENGTH: f64 = 2.5;
pub const INSTRUMENTAL: &str = "[instrumental]";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Line,
    /// Sung behind the main voice, written in brackets.
    Backing,
    /// Such as "Chorus".
    Heading,
    /// Nobody sings for a while.
    Break,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub kind: Kind,
    pub text: String,
    /// In milliseconds, if the lyrics are timed.
    pub start: u32,
    /// When each of its words begins, if that is known.
    pub words: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum From {
    User,
    File,
    Online,
}

#[derive(Debug, PartialEq)]
pub enum Lyrics {
    Timed(Vec<Line>, From),
    Plain(Vec<Line>, From),
    Instrumental,
    /// Nobody has them, or the user said that what was found is wrong.
    None,
    /// The internet couldn't be reached.
    Unreachable,
}

/// Where the lyrics of one song are kept.
struct Shelf {
    /// Pasted by the user. An empty file means they want none.
    own: PathBuf,
    found: PathBuf,
    miss: PathBuf,
    /// The times Rustify worked out itself.
    synced: PathBuf,
}

impl Shelf {
    fn of(folder: &Path, track: &Track) -> Self {
        let name = [track.volume.as_bytes(), b"\0", track.rel_path.as_bytes()].concat();
        let name = covers::hash(&name);
        let file = |ending: &str| folder.join(format!("{name:016x}.{ending}"));
        Self {
            own: file("own.lrc"),
            found: file("lrc"),
            miss: file("none"),
            synced: file("sync.lrc"),
        }
    }
}

/// Everything there is without the internet.
pub fn at_hand(folder: &Path, track: &Track) -> Option<Lyrics> {
    let shelf = Shelf::of(folder, track);
    if let Ok(own) = fs::read_to_string(&shelf.own) {
        return Some(parse(&own, From::User));
    }
    let drive = volume::online().remove(&track.volume);
    if let Some(path) = drive.map(|drive| drive.join(&track.rel_path)) {
        let beside = fs::read(path.with_extension("lrc")).ok();
        let beside = beside.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        for text in beside.into_iter().chain(tags::lyrics(&path)) {
            let lyrics = parse(&text, From::File);
            if lyrics != Lyrics::None {
                return Some(lyrics);
            }
        }
    }
    let found = fs::read_to_string(&shelf.found).ok()?;
    Some(parse(&found, From::Online))
}

/// Asks LRCLIB, unless it had nothing not long ago. `again` asks anyway.
pub fn look_up(folder: &Path, track: &Track, again: bool) -> Lyrics {
    let shelf = Shelf::of(folder, track);
    let age = fs::metadata(&shelf.miss).and_then(|file| file.modified());
    let recent = age.is_ok_and(|at| at.elapsed().is_ok_and(|age| age < MISS_LASTS));
    if recent && !again {
        return Lyrics::None;
    }
    match find(&online::Library::default(), track) {
        Ok(Some(text)) => {
            let _ = fs::create_dir_all(folder);
            let _ = fs::write(&shelf.found, &text);
            let _ = fs::remove_file(&shelf.miss);
            parse(&text, From::Online)
        }
        Ok(None) => {
            let _ = fs::create_dir_all(folder);
            let _ = fs::write(&shelf.miss, "");
            Lyrics::None
        }
        Err(_) => Lyrics::Unreachable,
    }
}

/// Keeps what the user pasted. Nothing at all means this song should show none.
pub fn keep(folder: &Path, track: &Track, text: &str) -> Result<()> {
    fs::create_dir_all(folder)?;
    Ok(fs::write(Shelf::of(folder, track).own, tidy(text))?)
}

/// Forgets what the user pasted or refused, and what was found online.
pub fn forget(folder: &Path, track: &Track) {
    let shelf = Shelf::of(folder, track);
    for file in [shelf.own, shelf.found, shelf.miss, shelf.synced] {
        let _ = fs::remove_file(file);
    }
}

/// What came of working out the times of some lyrics.
#[derive(Clone, Debug, PartialEq)]
pub enum Synced {
    NotTried,
    /// It couldn't tell when they are sung, or the user didn't like the result.
    Unsure,
    Done(Vec<Line>),
}

/// The times worked out for exactly these lyrics, if they were.
pub fn synced(folder: &Path, track: &Track, lines: &[Line], timed: bool) -> Synced {
    let Ok(text) = fs::read_to_string(Shelf::of(folder, track).synced) else {
        return Synced::NotTried;
    };
    let (first, rest) = text.split_once('\n').unwrap_or((&text, ""));
    if first != mark(track, lines, timed) {
        return Synced::NotTried;
    }
    match parse(rest, From::User) {
        Lyrics::Timed(lines, _) => Synced::Done(lines),
        _ => Synced::Unsure,
    }
}

/// Keeps the times worked out for some lyrics. None if they shouldn't be tried again.
pub fn keep_synced(
    folder: &Path,
    track: &Track,
    (lines, timed): (&[Line], bool),
    times: Option<&[Line]>,
) -> Result<()> {
    fs::create_dir_all(folder)?;
    let times = times.map_or(String::new(), |times| write(times, true));
    let text = format!("{}\n{times}", mark(track, lines, timed));
    Ok(fs::write(Shelf::of(folder, track).synced, text)?)
}

/// Tells which words and which recording some times belong to.
fn mark(track: &Track, lines: &[Line], timed: bool) -> String {
    let length = track.duration_ms.unwrap_or(0);
    let text = format!("{length}\n{}", write(lines, timed));
    format!("[by:Rustify {:016x}]", covers::hash(text.as_bytes()))
}

/// The best lyrics in the library that are surely this song's.
fn find(library: &online::Library, track: &Track) -> Result<Option<String>> {
    let length = track.duration_ms.map(|ms| ms as f64 / 1000.0);
    // Uploads are often called "artist - song", with the uploader as the artist.
    let mut names = vec![(
        track.title.as_str(),
        track.artist.as_deref().unwrap_or_default(),
    )];
    names.extend(
        track
            .title
            .split_once(" - ")
            .map(|(artist, title)| (title.trim(), artist.trim())),
    );
    for (title, artist) in names {
        if title.is_empty() || artist.is_empty() {
            continue;
        }
        let songs = library.search(title, artist)?;
        if let Some(text) = choose(title, artist, length, songs) {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

fn choose(title: &str, artist: &str, length: Option<f64>, songs: Vec<Words>) -> Option<String> {
    let mut best: Option<(u8, f64, String)> = None;
    for song in songs {
        let Some(exact) = online::same_song(title, artist, &song.track_name, &song.artist_name)
        else {
            continue;
        };
        let off = match (length, song.duration) {
            (Some(length), Some(other)) => (length - other).abs(),
            _ => f64::MAX,
        };
        let filled = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
        let (timed, plain) = (filled(song.synced_lyrics), filled(song.plain_lyrics));
        // Another length means another cut, where the timing is off but the words are the same.
        // That holds only if the names agree to the letter, or it could be a remix.
        let (rank, text) = match (timed, plain) {
            (Some(timed), _) if off <= SAME_LENGTH => (0, timed),
            (_, Some(plain)) if off <= SAME_LENGTH => (1, plain),
            (None, None) if song.instrumental && off <= SAME_LENGTH => (2, INSTRUMENTAL.into()),
            (_, Some(plain)) if exact => (3, plain),
            _ => continue,
        };
        let better = best
            .as_ref()
            .is_none_or(|(other, by, _)| (rank, off) < (*other, *by));
        if better {
            best = Some((rank, off, text));
        }
    }
    best.map(|(.., text)| text)
}

/// Reads plain text and the LRC format, `[01:23.45] words`.
pub fn parse(text: &str, from: From) -> Lyrics {
    if text.trim() == INSTRUMENTAL {
        return Lyrics::Instrumental;
    }
    let mut timed: Vec<Line> = Vec::new();
    let mut plain: Vec<Line> = Vec::new();
    // Positive shifts the words earlier.
    let mut offset = 0i64;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let mut rest = line.trim();
        let mut starts = Vec::new();
        while let Some((stamp, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            if let Some(start) = time(stamp) {
                starts.push(start);
            } else if let Some(by) = stamp.strip_prefix("offset:") {
                offset = by.trim().parse().unwrap_or(0);
            } else {
                break;
            }
            rest = after.trim_start();
        }
        let (words, times) = word_times(rest);
        if starts.is_empty() {
            plain.extend(plain_line(&words, plain.last()));
        }
        timed.extend(starts.into_iter().map(|start| Line {
            kind: kind(&words),
            text: words.clone(),
            start,
            words: times.clone(),
        }));
    }
    if timed.iter().any(|line| !line.text.is_empty()) {
        return Lyrics::Timed(with_breaks(timed, offset), from);
    }
    while plain.last().is_some_and(|line| line.text.is_empty()) {
        plain.pop();
    }
    if plain.is_empty() {
        Lyrics::None
    } else {
        Lyrics::Plain(plain, from)
    }
}

/// Blank lines part the verses, so one in a row is kept.
fn plain_line(words: &str, last: Option<&Line>) -> Option<Line> {
    let tagged = |name: &str| words.strip_prefix('[').is_some_and(|w| w.starts_with(name));
    if ["ti:", "ar:", "al:", "by:", "au:", "length:", "re:", "ve:"]
        .into_iter()
        .any(tagged)
    {
        return None;
    }
    if words.is_empty() && last.is_none_or(|last| last.text.is_empty()) {
        return None;
    }
    let heading = words.strip_prefix('[').and_then(|w| w.strip_suffix(']'));
    Some(Line {
        kind: heading.map_or_else(|| kind(words), |_| Kind::Heading),
        text: heading.unwrap_or(words).trim().into(),
        start: 0,
        words: Vec::new(),
    })
}

fn kind(words: &str) -> Kind {
    let inside = words.strip_prefix('(').and_then(|w| w.strip_suffix(')'));
    if inside.is_some_and(|inside| !inside.contains([')', '('])) {
        Kind::Backing
    } else {
        Kind::Line
    }
}

/// Puts the lines in order and marks long stretches without singing.
fn with_breaks(mut lines: Vec<Line>, offset: i64) -> Vec<Line> {
    for line in &mut lines {
        for time in line.words.iter_mut().chain([&mut line.start]) {
            *time = (*time as i64 - offset).max(0) as u32;
        }
    }
    lines.sort_by_key(|line| line.start);
    let pause = |start| Line {
        kind: Kind::Break,
        text: String::new(),
        start,
        words: Vec::new(),
    };
    let mut all: Vec<Line> = Vec::with_capacity(lines.len() + 4);
    if lines.first().is_some_and(|line| line.start >= BREAK / 2) {
        all.push(pause(0));
    }
    for (i, line) in lines.iter().enumerate() {
        // An empty line says when the one before it ends.
        if !line.text.is_empty() {
            all.push(line.clone());
            continue;
        }
        let next = lines[i + 1..].iter().find(|line| !line.text.is_empty());
        let long = next.is_some_and(|next| next.start - line.start >= BREAK);
        if long && all.last().is_none_or(|last| last.kind != Kind::Break) {
            all.push(pause(line.start));
        }
    }
    all
}

/// `01:23.45`, `01:23:45` and `01:23` in milliseconds.
fn time(stamp: &str) -> Option<u32> {
    let (minutes, rest) = stamp.trim().split_once(':')?;
    let (seconds, part) = rest.split_once(['.', ':']).unwrap_or((rest, "0"));
    let digits = |text: &str| {
        let fine = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        fine.then(|| text.parse::<u32>().ok()).flatten()
    };
    let part: f64 = format!("0.{}", digits(part).map(|_| part)?).parse().ok()?;
    let whole = digits(minutes)?.checked_mul(60)?;
    let whole = whole.checked_add(digits(seconds)?)?.checked_mul(1000)?;
    whole.checked_add((part * 1000.0).round() as u32)
}

/// Some files time every word, as in `<00:12.00> like <00:12.40> this`. The times only count if
/// every word has one.
fn word_times(text: &str) -> (String, Vec<u32>) {
    let mut kept: Vec<&str> = Vec::new();
    let mut times = Vec::new();
    let mut rest = text;
    let mut waiting = None;
    loop {
        // Up to the next time, or to the end.
        let next = rest.match_indices('<').find_map(|(at, _)| {
            let (stamp, after) = rest[at + 1..].split_once('>')?;
            Some((at, time(stamp)?, after))
        });
        let words = next.map_or(rest, |(at, ..)| &rest[..at]);
        for word in words.split_whitespace() {
            kept.push(word);
            times.extend(waiting.take());
        }
        let Some((_, stamp, after)) = next else {
            break;
        };
        (waiting, rest) = (Some(stamp), after);
    }
    if times.len() != kept.len() {
        times.clear();
    }
    (kept.join(" "), times)
}

/// Takes out what websites leave between the words when copying a page.
fn tidy(text: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines().map(str::trim) {
        let lower = line.to_lowercase();
        let counted = |end: &str| {
            let count = lower.strip_suffix(end).map(str::trim);
            count.is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
        };
        let junk = lower == "you might also like"
            || lower.starts_with("see ") && lower.ends_with(" live")
            || lower.starts_with("get tickets as low as")
            || counted("embed")
            || counted("contributors")
            || counted("contributor");
        if !junk {
            kept.push(line);
        }
    }
    kept.join("\n").trim().to_string()
}

/// The opposite of `parse`, for changing them.
pub fn write(lines: &[Line], timed: bool) -> String {
    let stamp = |ms: u32| {
        let (minutes, ms) = (ms / 60_000, ms % 60_000);
        format!("{minutes:02}:{:02}.{:02}", ms / 1000, ms % 1000 / 10)
    };
    let lines = lines.iter().map(|line| match line.kind {
        _ if timed => {
            let words = line.text.split_whitespace().zip(&line.words);
            let words: Vec<String> = words
                .map(|(word, &start)| format!("<{}>{word}", stamp(start)))
                .collect();
            let text = match words.is_empty() {
                true => line.text.clone(),
                false => words.join(" "),
            };
            format!("[{}] {text}", stamp(line.start))
        }
        Kind::Heading => format!("[{}]", line.text),
        _ => line.text.clone(),
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// The line being sung at a moment, if the song has come that far.
pub fn line_at(lines: &[Line], ms: u32) -> Option<usize> {
    lines
        .partition_point(|line| line.start <= ms)
        .checked_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str, artist: &str, seconds: f64, timed: &str, plain: &str) -> Words {
        Words {
            track_name: title.into(),
            artist_name: artist.into(),
            duration: Some(seconds),
            instrumental: false,
            synced_lyrics: Some(timed.into()),
            plain_lyrics: Some(plain.into()),
        }
    }

    #[test]
    fn reads_times() {
        assert_eq!(time("01:02.50"), Some(62_500));
        assert_eq!(time("1:02:5"), Some(62_500));
        assert_eq!(time("00:07"), Some(7_000));
        assert_eq!(time("00:07.123"), Some(7_123));
        for wrong in ["ar: someone", "Chorus", "1:", ":5", "99999999:00", ""] {
            assert_eq!(time(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn reads_timed_lyrics_with_repeats_and_breaks() {
        let text = "\u{feff}[ar:someone]\n[00:10.00][00:30.00]again\n[00:12.00](ooh)\n\
                    [00:14.00]\n[00:32.00]<00:32.00>last <00:32.50>one\n[00:34.00]\n";
        let Lyrics::Timed(lines, From::File) = parse(text, From::File) else {
            panic!("not timed");
        };
        let told: Vec<_> = lines
            .iter()
            .map(|line| (line.kind, line.text.as_str(), line.start))
            .collect();
        assert_eq!(
            told,
            [
                (Kind::Break, "", 0),
                (Kind::Line, "again", 10_000),
                (Kind::Backing, "(ooh)", 12_000),
                (Kind::Break, "", 14_000),
                (Kind::Line, "again", 30_000),
                (Kind::Line, "last one", 32_000),
            ]
        );
        let again = parse(&write(&lines, true), From::File);
        assert_eq!(again, Lyrics::Timed(lines.clone(), From::File));
        assert_eq!(line_at(&lines, 11_000), Some(1));
        assert_eq!(line_at(&lines[1..], 0), None);

        let Lyrics::Timed(lines, _) = parse("[offset:500]\n[00:01.00]a", From::File) else {
            panic!("not timed");
        };
        assert_eq!(lines[0].start, 500);
    }

    #[test]
    fn reads_and_writes_the_times_of_words() {
        let text = "[00:02.00] <00:02.00>one <00:02.50>two\n[00:04.00] <3 <00:04.50>half";
        let Lyrics::Timed(lines, _) = parse(text, From::User) else {
            panic!("not timed");
        };
        assert_eq!(lines[0].words, [2000, 2500]);
        assert_eq!(
            (lines[1].text.as_str(), lines[1].words.len()),
            ("<3 half", 0)
        );
        assert!(write(&lines, true).starts_with("[00:02.00] <00:02.00>one <00:02.50>two\n"));
        let Lyrics::Timed(lines, _) = parse(&format!("[offset:500]\n{text}"), From::User) else {
            panic!("not timed");
        };
        assert_eq!(lines[0].words, [1500, 2000]);
    }

    #[test]
    fn keeps_times_for_the_words_they_belong_to() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let track = Track {
            rel_path: "a.mp3".into(),
            ..Track::default()
        };
        let lines = |text| match parse(text, From::User) {
            Lyrics::Plain(lines, _) | Lyrics::Timed(lines, _) => lines,
            other => panic!("{other:?}"),
        };
        let (plain, timed) = (lines("one two\nthree"), lines("[00:01.00] one two"));
        let folder = folder.path();
        assert_eq!(synced(folder, &track, &plain, false), Synced::NotTried);
        keep_synced(folder, &track, (&plain, false), Some(&timed))?;
        let found = synced(folder, &track, &plain, false);
        assert_eq!(found, Synced::Done(timed));
        let changed = lines("one two\nfour");
        assert_eq!(synced(folder, &track, &changed, false), Synced::NotTried);
        keep_synced(folder, &track, (&plain, false), None)?;
        assert_eq!(synced(folder, &track, &plain, false), Synced::Unsure);
        Ok(())
    }

    #[test]
    fn reads_plain_lyrics_and_cleans_pasted_ones() {
        let pasted =
            "12 Contributors\n[Verse 1]\none <3\n\n\nYou might also like\n(two)\n\n34Embed";
        let Lyrics::Plain(lines, From::User) = parse(&tidy(pasted), From::User) else {
            panic!("not plain");
        };
        let told: Vec<_> = lines
            .iter()
            .map(|line| (line.kind, line.text.as_str()))
            .collect();
        assert_eq!(
            told,
            [
                (Kind::Heading, "Verse 1"),
                (Kind::Line, "one <3"),
                (Kind::Line, ""),
                (Kind::Backing, "(two)"),
            ]
        );
        let again = parse(&write(&lines, false), From::User);
        assert_eq!(again, Lyrics::Plain(lines, From::User));
        assert_eq!(parse(" \n", From::User), Lyrics::None);
        assert_eq!(parse(INSTRUMENTAL, From::Online), Lyrics::Instrumental);
    }

    #[test]
    fn takes_only_what_is_surely_this_song() {
        let pick = |songs| choose("angel", "wifiskeleton", Some(62.0), songs);
        // The closest in length, whatever the order.
        let songs = vec![
            song("angel", "Massive Attack", 62.0, "wrong", "wrong"),
            song("Angel", "wifiskeleton", 64.0, "close", "x"),
            song("angel", "Wifiskeleton & aeter", 62.3, "exact", "x"),
        ];
        assert_eq!(pick(songs).as_deref(), Some("exact"));
        // Another cut has the same words, but not at the same time.
        let songs = vec![song("angel", "wifiskeleton", 90.0, "timed", "words")];
        assert_eq!(pick(songs).as_deref(), Some("words"));
        // A remix may have others.
        let songs = vec![song(
            "angel (remix)",
            "wifiskeleton",
            90.0,
            "timed",
            "words",
        )];
        assert_eq!(pick(songs), None);
        let songs = vec![song("angels", "wifiskeleton", 62.0, "timed", "words")];
        assert_eq!(pick(songs), None);
    }

    #[test]
    fn keeps_what_the_user_wants() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let track = Track {
            rel_path: "a.mp3".into(),
            title: "a".into(),
            ..Track::default()
        };
        assert!(at_hand(folder.path(), &track).is_none());
        keep(folder.path(), &track, "my words")?;
        let found = at_hand(folder.path(), &track);
        assert!(matches!(found, Some(Lyrics::Plain(_, From::User))));
        keep(folder.path(), &track, "")?;
        assert_eq!(at_hand(folder.path(), &track), Some(Lyrics::None));
        forget(folder.path(), &track);
        assert!(at_hand(folder.path(), &track).is_none());
        Ok(())
    }
}
