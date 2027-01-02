//! Finds out when each word of a song is sung, so lyrics without times can follow the music.
//!
//! The words are known and so is their order, which makes this much easier than writing down what
//! is sung: a model says how likely each piece of a word is at every moment, and of all the ways
//! to lay the words over the song, the likeliest wins.
//!
//! All of it runs in a second process with a lower priority, which ends after one song. So
//! nothing of it stays in memory, and nothing it does can disturb the music.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::decoder::Decoder;
use crate::hear::{self, Heard};
use crate::lyrics::{Kind, Line, BREAK};
use crate::resample::Resampler;
use crate::ytdlp::{self, Running};

/// How the app starts itself for this.
pub const ARGUMENT: &str = "--sync-lyrics";
pub const PIECES: &str = "tokens.txt";

/// How much a step between two words costs, so they stay together.
const WAIT: f32 = 0.2;
/// The least a piece can score. Words the model can't make out may cost only so much.
const FLOOR: f32 = -12.0;
/// What skipping over singing that isn't in the lyrics costs.
const ASIDE: f32 = -3.0;
/// The model notices a word a little after it began. Measured on songs with known times.
const LATE: i64 = 200;
/// A line scoring better than this was clearly heard. With someone else's lyrics hardly any is,
/// with the right ones most are.
const CLEAR: f32 = -6.0;
const ENOUGH_CLEAR: f32 = 0.45;
/// A single word below this is placed by its neighbours instead.
const VAGUE: f32 = -9.0;
/// Longer ones are mixes, not songs.
const LONGEST: usize = 20 * 60 * hear::RATE as usize;

#[derive(Serialize, Deserialize)]
struct Job {
    song: PathBuf,
    folder: PathBuf,
    lines: Vec<String>,
    /// Whether to take the best there is, however bad.
    anyway: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Report {
    Progress(f32),
    /// None if the words don't seem to be this song's.
    Done(Option<Vec<Timed>>),
    Failed(String),
}

/// When a line begins and ends, and each of its words begins, in milliseconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Timed {
    start: u32,
    end: u32,
    words: Vec<u32>,
}

/// Gives the lines of a song their times. None if it can't tell, which is the case for other
/// languages than English and for lyrics of another song. With `anyway` it makes its best guess.
pub fn run(
    folder: &Path,
    song: &Path,
    lines: &[Line],
    anyway: bool,
    mut progress: impl FnMut(f32),
) -> Result<Option<Vec<Line>>> {
    let sung: Vec<&Line> = lines
        .iter()
        .filter(|line| matches!(line.kind, Kind::Line | Kind::Backing) && !line.text.is_empty())
        .collect();
    let job = Job {
        song: song.into(),
        folder: folder.into(),
        lines: sung.iter().map(|line| line.text.clone()).collect(),
        anyway,
    };
    let mut command = Command::new(std::env::current_exe()?);
    command.arg(ARGUMENT).stdin(Stdio::piped());
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    ytdlp::quietly(&mut command);
    let mut running = Running::start(&mut command)?;
    let mut input = running.child.stdin.take().context("no way in")?;
    input.write_all(serde_json::to_string(&job)?.as_bytes())?;
    drop(input);
    let output = running.child.stdout.take().context("no way out")?;
    for report in BufReader::new(output).lines() {
        match serde_json::from_str(&report?)? {
            Report::Progress(part) => progress(part),
            Report::Failed(reason) => bail!("{reason}"),
            Report::Done(None) => return Ok(None),
            Report::Done(Some(times)) => return Ok(Some(joined(&sung, &times))),
        }
    }
    bail!("listening to the song stopped halfway")
}

/// The second process: takes one job from its input and reports on its output.
pub fn serve() -> Result<()> {
    let job: Job = serde_json::from_reader(std::io::stdin().lock())?;
    let say = |report: &Report| {
        let mut output = std::io::stdout().lock();
        let _ = writeln!(
            output,
            "{}",
            serde_json::to_string(report).unwrap_or_default()
        );
        let _ = output.flush();
    };
    say(&match work(&job, |part| say(&Report::Progress(part))) {
        Ok(times) => Report::Done(times),
        Err(error) => Report::Failed(format!("{error:#}")),
    });
    Ok(())
}

fn work(job: &Job, progress: impl FnMut(f32)) -> Result<Option<Vec<Timed>>> {
    let sound = sound(&job.song)?;
    let pieces = std::fs::read_to_string(job.folder.join(PIECES))?;
    let heard = hear::listen(&job.folder, &sound, progress)?;
    Ok(place(
        &Pieces::read(&pieces),
        &heard,
        &job.lines,
        job.anyway,
    ))
}

/// The whole song in mono, at the rate the model wants.
fn sound(song: &Path) -> Result<Vec<f32>> {
    let mut decoder = Decoder::open(Box::new(File::open(song)?))?;
    let mut resampler =
        (decoder.rate() != hear::RATE).then(|| Resampler::new(decoder.rate(), hear::RATE));
    let (mut block, mut changed, mut mono) = (Vec::new(), Vec::new(), Vec::new());
    let mut add = |samples: &[f32]| {
        mono.extend(samples.chunks_exact(2).map(|s| (s[0] + s[1]) / 2.0));
        mono.len() <= LONGEST
    };
    while decoder.read(&mut block)? {
        let samples = match &mut resampler {
            Some(resampler) => {
                changed.clear();
                resampler.run(&block, &mut changed);
                &changed
            }
            None => &block,
        };
        ensure!(add(samples), "too long for this");
    }
    if let Some(resampler) = &mut resampler {
        changed.clear();
        resampler.finish(&mut changed);
        add(&changed);
    }
    ensure!(mono.len() > hear::RATE as usize, "too short for this");
    Ok(mono)
}

/// The pieces of words the model knows. Those that only differ in capitals count as one.
struct Pieces {
    ids: HashMap<String, Vec<usize>>,
    /// The longest one, in letters.
    longest: usize,
    /// Full stops and the like, which aren't heard but come between words.
    marks: Vec<usize>,
    nothing: usize,
}

/// Stands for the space before a word.
const SPACE: char = '▁';

impl Pieces {
    fn read(list: &str) -> Self {
        let mut pieces = Self {
            ids: HashMap::new(),
            longest: 1,
            marks: Vec::new(),
            nothing: 0,
        };
        for line in list.lines() {
            let Some((text, id)) = line.rsplit_once(' ') else {
                continue;
            };
            let Ok(id) = id.trim().parse() else { continue };
            match text {
                "<blk>" => pieces.nothing = id,
                "<unk>" => {}
                "." | "," | "?" | "!" => pieces.marks.push(id),
                _ => {
                    pieces.longest = pieces.longest.max(text.chars().count());
                    pieces.ids.entry(text.to_lowercase()).or_default().push(id);
                }
            }
        }
        pieces
    }
}

/// A piece that fits somewhere in the lyrics.
struct Fit {
    from: usize,
    to: usize,
    /// None for a letter the model doesn't know.
    id: Option<usize>,
}

/// A word as it sounds: where it is written, and where it begins in the letters of the song.
struct Word {
    line: usize,
    /// Which of the line's words it belongs to. A word like "21" sounds like two.
    written: usize,
    from: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Gap {
    InWord,
    BetweenWords,
    BetweenLines,
}

/// Lays the lines over what was heard.
fn place(pieces: &Pieces, heard: &Heard, lines: &[String], anyway: bool) -> Option<Vec<Timed>> {
    let mut letters: Vec<char> = Vec::new();
    let mut words: Vec<Word> = Vec::new();
    for (line, text) in lines.iter().enumerate() {
        for (written, word) in text.split_whitespace().enumerate() {
            for sound in spoken(word).split_whitespace() {
                words.push(Word {
                    line,
                    written,
                    from: letters.len(),
                });
                letters.push(SPACE);
                letters.extend(sound.chars());
            }
        }
    }
    if words.len() < 3 {
        return None;
    }

    let mut fits: Vec<Fit> = Vec::new();
    let mut text = String::new();
    for from in 0..letters.len() {
        text.clear();
        for to in from + 1..=letters.len().min(from + pieces.longest) {
            text.push(letters[to - 1]);
            let ids = pieces.ids.get(&text).into_iter().flatten();
            fits.extend(ids.map(|&id| Fit {
                from,
                to,
                id: Some(id),
            }));
            if to == from + 1 && !pieces.ids.contains_key(&text) {
                fits.push(Fit { from, to, id: None });
            }
        }
    }
    let mut gaps = vec![Gap::InWord; letters.len() + 1];
    for (i, word) in words.iter().enumerate() {
        let starts_line = i == 0 || words[i - 1].line != word.line;
        gaps[word.from] = match starts_line {
            true => Gap::BetweenLines,
            false => Gap::BetweenWords,
        };
    }
    gaps[letters.len()] = Gap::BetweenLines;

    let sung = best_path(pieces, heard, &fits, &gaps)?;
    let mut spots: Vec<Option<Spot>> = vec![None; words.len()];
    for (fit, first, last, score) in sung {
        let word = words.partition_point(|word| word.from <= fits[fit].from) - 1;
        let spot = spots[word].get_or_insert(Spot {
            first,
            last,
            score: 0.0,
            pieces: 0.0,
        });
        spot.last = last;
        spot.score += score;
        spot.pieces += 1.0;
    }
    let spots: Option<Vec<Spot>> = spots.into_iter().collect();
    let spots = spots?;

    // Whether the words were there at all.
    let mut scores = vec![(0.0, 0.0); lines.len()];
    for (word, spot) in words.iter().zip(&spots) {
        scores[word.line].0 += spot.score / spot.pieces;
        scores[word.line].1 += 1.0;
    }
    let scores = scores.iter().filter(|(_, count)| *count > 0.0);
    let clear: Vec<bool> = scores.map(|(sum, count)| sum / count > CLEAR).collect();
    let share = clear.iter().filter(|&&clear| clear).count() as f32 / clear.len() as f32;
    (anyway || share >= ENOUGH_CLEAR).then(|| times(lines, &words, &spots))
}

/// Where a word was heard, in steps, and how well.
#[derive(Clone, Copy)]
struct Spot {
    first: usize,
    last: usize,
    score: f32,
    pieces: f32,
}

/// The likeliest way through the song. Returns the pieces sung with their first and last step
/// and their score.
fn best_path(
    pieces: &Pieces,
    heard: &Heard,
    fits: &[Fit],
    gaps: &[Gap],
) -> Option<Vec<(usize, usize, usize, f32)>> {
    const NEVER: f32 = f32::MIN / 4.0;
    let steps = heard.scores.len() / heard.pieces.max(1);
    // At any moment either a piece is being sung, or it is quiet before a certain letter.
    let places = fits.len() + gaps.len();
    if steps == 0 || places > u16::MAX as usize {
        return None;
    }
    let mut ending: Vec<Vec<usize>> = vec![Vec::new(); gaps.len()];
    for (i, fit) in fits.iter().enumerate() {
        ending[fit.to].push(i);
    }
    let end = gaps.len() - 1;
    let mut came_from = vec![0u16; steps * places];
    let mut now = vec![NEVER; places];
    let mut next = vec![NEVER; places];
    for step in 0..steps {
        let scores = &heard.scores[step * heard.pieces..][..heard.pieces];
        let quiet = scores[pieces.nothing] - WAIT;
        let marks = pieces.marks.iter().map(|&mark| scores[mark]);
        let between = marks.fold(scores[pieces.nothing], f32::max) - WAIT;
        let score = |id: Option<usize>| id.map_or(FLOOR, |id| scores[id].max(FLOOR));
        let gap_score = |gap: Gap| match gap {
            Gap::InWord => quiet.max(FLOOR),
            Gap::BetweenWords => between.max(FLOOR),
            Gap::BetweenLines => (between + WAIT).max(ASIDE),
        };
        if step == 0 {
            now[fits.len()] = gap_score(gaps[0]);
            for (i, fit) in fits.iter().enumerate().filter(|(_, fit)| fit.from == 0) {
                now[i] = score(fit.id);
            }
            continue;
        }
        let from = &mut came_from[step * places..][..places];
        for (i, fit) in fits.iter().enumerate() {
            let mut best = (now[i], i);
            let mut offer = |place: usize| {
                if now[place] > best.0 {
                    best = (now[place], place);
                }
            };
            offer(fits.len() + fit.from);
            // The same piece twice needs a pause, or it would be heard as one.
            let before = ending[fit.from].iter();
            before
                .filter(|&&b| fits[b].id != fit.id)
                .for_each(|&b| offer(b));
            next[i] = best.0 + score(fit.id);
            from[i] = best.1 as u16;
        }
        for (letter, gap) in gaps.iter().enumerate() {
            let place = fits.len() + letter;
            let mut best = (now[place], place);
            for &before in &ending[letter] {
                if now[before] > best.0 {
                    best = (now[before], before);
                }
            }
            next[place] = best.0 + gap_score(*gap);
            from[place] = best.1 as u16;
        }
        std::mem::swap(&mut now, &mut next);
    }

    let last = ending[end].iter().copied().chain([fits.len() + end]);
    let mut place = last.max_by(|&a, &b| now[a].total_cmp(&now[b]))?;
    if now[place] < NEVER / 2.0 {
        // More words than there is time for.
        return None;
    }
    let mut sung: Vec<(usize, usize, usize, f32)> = Vec::new();
    for step in (0..steps).rev() {
        if let Some(fit) = fits.get(place) {
            let score = fit.id.map_or(FLOOR, |id| {
                heard.scores[step * heard.pieces + id].max(FLOOR)
            });
            match sung
                .last_mut()
                .filter(|(i, first, ..)| *i == place && *first == step + 1)
            {
                Some((_, first, _, best)) => {
                    *first = step;
                    *best = best.max(score);
                }
                None => sung.push((place, step, step, score)),
            }
        }
        place = came_from[step * places + place] as usize;
    }
    sung.reverse();
    Some(sung)
}

/// Turns the spots of the spoken words into times for the written ones.
fn times(lines: &[String], words: &[Word], spots: &[Spot]) -> Vec<Timed> {
    let ms = |step: usize| ((step as f64 * hear::STEP * 1000.0) as i64 - LATE).max(0);
    let mut all: Vec<Timed> = Vec::with_capacity(lines.len());
    for (line, text) in lines.iter().enumerate() {
        let before = all.last().map_or(0, |line: &Timed| line.end as i64);
        let count = text.split_whitespace().count();
        // Words the model couldn't make out, and signs that make no sound, have no time yet.
        let mut starts: Vec<Option<i64>> = vec![None; count];
        let mut end = before;
        let mut first = None;
        for (word, spot) in words
            .iter()
            .zip(spots)
            .filter(|(word, _)| word.line == line)
        {
            first.get_or_insert(ms(spot.first));
            end = end.max(ms(spot.last + 1) + LATE);
            if spot.score / spot.pieces > VAGUE {
                starts[word.written].get_or_insert(ms(spot.first));
            }
        }
        let start = first.unwrap_or(before);
        if let Some(word) = starts.first_mut() {
            *word = Some(start);
        }
        fill(&mut starts, end);
        let mut last = all.last().map_or(0, |line: &Timed| line.start as i64 + 1);
        let words: Vec<u32> = starts
            .into_iter()
            .map(|at| {
                last = last.max(at.unwrap_or(start));
                last as u32
            })
            .collect();
        let start = words.first().copied().unwrap_or(last as u32);
        all.push(Timed {
            start,
            end: (end.max(last) as u32).max(start),
            words,
        });
    }
    all
}

/// Spreads the words without a time evenly between the ones around them.
fn fill(starts: &mut [Option<i64>], end: i64) {
    let mut known = 0;
    while known < starts.len() {
        let next = (known + 1..starts.len()).find(|&i| starts[i].is_some());
        let (until, at) = next.map_or((starts.len(), end), |i| (i, starts[i].unwrap_or(end)));
        let from = starts[known].unwrap_or(0);
        let step = (at - from).max(0) as f64 / (until - known) as f64;
        for i in known + 1..until {
            starts[i] = Some(from + (step * (i - known) as f64) as i64);
        }
        known = until;
    }
}

/// The lines with their times, and the long stretches without singing in between.
fn joined(lines: &[&Line], times: &[Timed]) -> Vec<Line> {
    let mut all = Vec::with_capacity(lines.len() + 4);
    for (i, (line, time)) in lines.iter().zip(times).enumerate() {
        all.push(Line {
            start: time.start,
            words: time.words.clone(),
            ..(*line).clone()
        });
        let next = times.get(i + 1).map_or(u32::MAX, |next| next.start);
        if next - time.end.min(next) >= BREAK {
            // An empty line is how the file says that this one is over.
            all.push(Line {
                kind: Kind::Line,
                text: String::new(),
                start: time.end,
                words: Vec::new(),
            });
        }
    }
    all
}

/// A word the way it is said, in small letters. Hyphens part it in two.
fn spoken(word: &str) -> String {
    let mut said = String::new();
    let mut number = String::new();
    let finish = |number: &mut String, said: &mut String| {
        if !number.is_empty() {
            *said += &format!(" {} ", spell(number));
            number.clear();
        }
    };
    for letter in word.chars().flat_map(char::to_lowercase) {
        if letter.is_ascii_digit() {
            number.push(letter);
            continue;
        }
        finish(&mut number, &mut said);
        match letter {
            '\'' | '’' | '‘' | '`' => said.push('\''),
            '&' => said += " and ",
            '$' => said.push('s'),
            '%' => said += " percent ",
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => said.push('a'),
            'è' | 'é' | 'ê' | 'ë' => said.push('e'),
            'ì' | 'í' | 'î' | 'ï' => said.push('i'),
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' => said.push('o'),
            'ù' | 'ú' | 'û' | 'ü' => said.push('u'),
            'ç' => said.push('c'),
            'ñ' => said.push('n'),
            letter if letter.is_alphanumeric() => said.push(letter),
            // A swear word with stars in it is still one word.
            '*' | '.' => {}
            _ => said.push(' '),
        }
    }
    finish(&mut number, &mut said);
    // Quotation marks at the edges aren't part of it.
    let words = said.split_whitespace().filter(|word| *word != "'");
    words.collect::<Vec<_>>().join(" ")
}

fn spell(number: &str) -> String {
    const SMALL: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 10] = [
        "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let below_hundred = |n: usize| match n {
        0..20 => SMALL[n].to_string(),
        _ if n.is_multiple_of(10) => TENS[n / 10].to_string(),
        _ => format!("{} {}", TENS[n / 10], SMALL[n % 10]),
    };
    let after_hundred = |n: usize| match n {
        1..10 => format!("oh {}", SMALL[n]),
        _ => below_hundred(n),
    };
    let value: usize = number.parse().unwrap_or(usize::MAX);
    match (number.len(), value) {
        (1 | 2, n) if !number.starts_with('0') || n == 0 => below_hundred(n.min(99)),
        // The way years are said, and most bigger numbers in songs.
        (4, 1000..=9999) if value.is_multiple_of(1000) => {
            format!("{} thousand", SMALL[value / 1000])
        }
        (4, 1000..=9999) if value.is_multiple_of(100) => {
            format!("{} hundred", below_hundred(value / 100))
        }
        (4, 2001..=2009) => format!("two thousand {}", SMALL[value % 10]),
        (4, 1000..=9999) => {
            format!(
                "{} {}",
                below_hundred(value / 100),
                after_hundred(value % 100)
            )
        }
        (3, 100..=999) if value.is_multiple_of(100) => format!("{} hundred", SMALL[value / 100]),
        (3, 100..=999) => format!("{} {}", SMALL[value / 100], after_hundred(value % 100)),
        _ => {
            let digits = number.bytes().map(|digit| SMALL[(digit - b'0') as usize]);
            digits.collect::<Vec<_>>().join(" ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A song in which `sung` is heard, one piece per step, `.` being nothing.
    fn heard(pieces: &Pieces, sung: &str) -> Heard {
        let count = 30;
        let steps = sung.split(' ');
        let scores = steps.flat_map(|piece| {
            let id = match piece {
                "." => pieces.nothing,
                piece => pieces.ids[piece][0],
            };
            (0..count).map(move |i| if i == id { -0.05 } else { -9.0 })
        });
        Heard {
            scores: scores.collect(),
            pieces: count,
        }
    }

    fn pieces() -> Pieces {
        let names = "▁ a b c d e n o t w ▁on ▁two ▁go e's . , <unk>";
        let names = names.split(' ').enumerate();
        let mut list: String = names.map(|(i, name)| format!("{name} {i}\n")).collect();
        list += "▁On 20\n<blk> 29\n";
        Pieces::read(&list)
    }

    #[test]
    fn finds_the_words() {
        let pieces = pieces();
        let lines = ["On, e!".to_string(), "two - go".into(), "on on".into()];
        // Between the lines something is sung that isn't in the lyrics.
        let heard = heard(
            &pieces,
            ". . . . ▁on . . ▁ e . . ▁ b b a . . ▁two . . . . ▁go . ▁on . . ▁on . .",
        );
        let times = place(&pieces, &heard, &lines, false).unwrap();
        let ms = |step: u32| step * 80 - 200;
        assert_eq!(times[0].words, [ms(4), ms(7)]);
        // The dash makes no sound, and goes halfway.
        assert_eq!(times[1].words, [ms(17), ms(17) + 200, ms(22)]);
        assert_eq!(times[2].words, [ms(24), ms(27)]);
        assert_eq!((times[0].start, times[0].end), (ms(4), 9 * 80));
    }

    #[test]
    fn gives_up_on_other_lyrics() {
        let pieces = pieces();
        let heard = heard(
            &pieces,
            ". . ▁on . . ▁two . . . . . ▁go . . ▁on . . . . . . . . . . . . .",
        );
        let other = ["bad bed".to_string(), "dab cab".into(), "ace".into()];
        assert_eq!(place(&pieces, &heard, &other, false), None);
        assert!(place(&pieces, &heard, &other, true).is_some());
        // More than fits into the song.
        let long = vec!["on two go on two go".to_string(); 20];
        assert_eq!(place(&pieces, &heard, &long, true), None);
        assert_eq!(place(&pieces, &heard, &["?!".to_string()], true), None);
    }

    #[test]
    fn says_words_the_way_they_sound() {
        for (word, sound) in [
            ("Don’t", "don't"),
            ("(Uh-huh)", "uh huh"),
            ("21", "twenty one"),
            ("1942,", "nineteen forty two"),
            ("2007", "two thousand seven"),
            ("808s", "eight oh eight s"),
            ("'til", "'til"),
            ("café", "cafe"),
            ("f**k", "fk"),
            ("-", ""),
        ] {
            assert_eq!(spoken(word), sound, "{word}");
        }
    }

    #[test]
    fn marks_long_pauses() {
        let line = |text: &str| Line {
            kind: Kind::Line,
            text: text.into(),
            start: 0,
            words: Vec::new(),
        };
        let (one, two) = (line("one"), line("two"));
        let time = |start, end| Timed {
            start,
            end,
            words: vec![start],
        };
        let all = joined(&[&one, &two], &[time(1000, 2000), time(9000, 9500)]);
        let told: Vec<_> = all.iter().map(|l| (l.text.as_str(), l.start)).collect();
        assert_eq!(told, [("one", 1000), ("", 2000), ("two", 9000), ("", 9500)]);
    }
}
