//! Picks the lyrics out of a Genius page that the user copied, menus, comments and all.

use crate::lyrics::INSTRUMENTAL;
use crate::online::letters;

/// What the clipboard holds.
#[derive(Debug, Default, PartialEq)]
pub struct Copied {
    pub text: String,
    /// The page it is from, if the browser tells.
    pub address: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum Found {
    /// The lyrics, and the name of the song if it was on the page.
    Lyrics(String, Option<String>),
    /// A page of Genius without lyrics, such as its search results.
    NoLyrics,
    /// Something else entirely, which is none of our business.
    Other,
}

/// How many lines "You might also like" puts between the verses: four songs and their artists.
const ADVERT: usize = 8;

pub fn read(copied: &Copied) -> Found {
    let text = clean(&copied.text);
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let from_genius = copied.address.as_deref().is_some_and(is_genius);
    let whole = lines
        .iter()
        .any(|line| line.contains("Genius Holdings") || line.starts_with("Search lyrics & more"));

    let end = lines.iter().position(|line| is_end(line));
    // Counted first, as a song can have "Lyrics" in its name.
    let counted = lines.iter().position(|line| is_count(line, "contributor"));
    let start = (counted.unwrap_or(0)..end.unwrap_or(lines.len()))
        .find(|&at| lines[at].ends_with(" Lyrics") || lines[at] == "Lyrics");

    let (words, name) = match (start, end) {
        (Some(start), Some(end)) => {
            let name = lines[start].trim_end_matches("Lyrics").trim();
            let words = &lines[start + 1..end];
            (after_description(words), Some(name.to_string()))
        }
        _ if whole => return Found::NoLyrics,
        // Only a part was selected, which has to look like lyrics or come from there.
        _ => {
            let words = &lines[start.map_or(0, |start| start + 1)..end.unwrap_or(lines.len())];
            let count = words.iter().filter(|line| !line.is_empty()).count();
            let headed = words.iter().any(|line| is_heading(line));
            if count < 4 || !from_genius && !headed {
                return Found::Other;
            }
            (words, None)
        }
    };

    let words = without_adverts(words);
    let said = words.iter().filter(|line| !line.is_empty());
    let said: Vec<&str> = said.copied().collect();
    if let [only] = said[..] {
        let only = only.to_lowercase();
        if only.contains("instrumental") {
            return Found::Lyrics(INSTRUMENTAL.into(), name);
        }
        if only.starts_with("lyrics for this song have yet to be") {
            return Found::NoLyrics;
        }
    }
    if said.iter().all(|line| is_heading(line)) {
        return Found::NoLyrics;
    }
    Found::Lyrics(words.join("\n").trim().to_string(), name)
}

/// Whether the page can be about this song. Only there to catch mix-ups, so it lets a lot pass.
pub fn may_be(page: &str, title: &str) -> bool {
    let words = |text: &str| -> Vec<String> {
        let words = text.split_whitespace().map(letters);
        words.filter(|word| !word.is_empty()).collect()
    };
    let (on_page, wanted) = (words(page), words(title));
    let (a, b) = (letters(page), letters(title));
    a.is_empty()
        || b.is_empty()
        || a == b
        || on_page.iter().all(|word| wanted.contains(word))
        || wanted.iter().all(|word| on_page.contains(word))
        || on_page
            .iter()
            .any(|word| word.chars().count() >= 3 && wanted.contains(word))
}

/// Takes out characters that can't be seen but stop lines from being recognised.
fn clean(text: &str) -> String {
    let unseen = |c| {
        matches!(c, '\u{ad}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}' | '\u{feff}')
    };
    text.chars().filter(|&c| !unseen(c)).collect()
}

fn is_genius(address: &str) -> bool {
    let host = address.strip_prefix("https://").unwrap_or_default();
    let host = host.split(['/', '?', '#']).next().unwrap_or_default();
    host == "genius.com" || host.ends_with(".genius.com")
}

fn is_heading(line: &str) -> bool {
    line.len() > 2 && line.starts_with('[') && line.ends_with(']')
}

/// Such as "20 Contributors" or "34Embed".
fn is_count(line: &str, of: &str) -> bool {
    let line = line.to_lowercase();
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ',');
    let rest = rest.trim_start_matches('k').trim();
    rest == of || rest.strip_suffix('s') == Some(of)
}

fn is_end(line: &str) -> bool {
    is_count(line, "embed") || line == "Have the inside scoop on this song?"
}

/// Some pages begin with a few words about the song, cut off by "Read More".
fn after_description<'a>(words: &'a [&'a str]) -> &'a [&'a str] {
    let heading = words.iter().position(|line| is_heading(line));
    let before = heading.unwrap_or(words.len()).min(12);
    let cut = words[..before]
        .iter()
        .position(|line| line.ends_with("Read More"));
    &words[cut.map_or(0, |cut| cut + 1)..]
}

fn without_adverts<'a>(words: &[&'a str]) -> Vec<&'a str> {
    let mut kept = Vec::with_capacity(words.len());
    let mut at = 0;
    while let Some(&line) = words.get(at) {
        at += 1;
        let lower = line.to_lowercase();
        if lower == "you might also like" {
            let next = words[at..].iter().take(ADVERT);
            let mut songs = next.take_while(|line| !line.is_empty()).count();
            if songs < ADVERT {
                // Fewer than usual end at a gap or the next part of the song.
                let heading = (0..songs).step_by(2).find(|i| is_heading(words[at + i]));
                songs = heading.unwrap_or(if songs % 2 == 0 { songs } else { 0 });
            }
            at += songs;
            kept.push("");
        } else if !(lower.starts_with("see ") && lower.ends_with(" live")
            || lower.starts_with("get tickets as low as"))
        {
            kept.push(line);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Laid out like a real page, with made-up words.
    fn page(words: &str) -> Copied {
        let text = format!(
            "Charts\nSign Up\nSearch lyrics & more\n\n\nCover art for Night Bus 🩸 by Neon Coast\n\
             Night Bus 🩸\nNeon Coast\nProducer\nsomeone\nJul. 16, 2024\n1 viewer\n\n\
             6 Contributors\nNight Bus 🩸 Lyrics\n{words}\n\n\n\nE\u{200b}mbed\nAbout\n\
             Have the inside scoop on this song?\nShare\nQ&A\nWho wrote “Night Bus”?\nComments\n\
             © 2027 ML Genius Holdings, LLC\nHot Songs:\nCreep\nView All"
        );
        Copied {
            text: text.replace('\n', "\r\n"),
            address: None,
        }
    }

    const ADVERTS: &str = "You might also like\nFirst\nA\n[Second]\nB & C\nThird\nD\nFourth\nE";

    fn lyrics(copied: &Copied) -> String {
        match read(copied) {
            Found::Lyrics(words, name) => {
                assert_eq!(name.as_deref(), Some("Night Bus 🩸"));
                words
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn finds_the_lyrics_on_a_page() {
        let words = format!("[Verse 1: a & b]\none\n(two)\n{ADVERTS}\n[Outro]\nthree");
        let wanted = "[Verse 1: a & b]\none\n(two)\n\n[Outro]\nthree";
        assert_eq!(lyrics(&page(&words)), wanted);
        // At the end, and in a song without headings.
        let words = format!("one\ntwo\n{ADVERTS}");
        assert_eq!(lyrics(&page(&words)), "one\ntwo");
        let words = format!("one\n{ADVERTS}\ntwo\n\nthree");
        assert_eq!(lyrics(&page(&words)), "one\n\ntwo\n\nthree");
        let words = "A song about a bus… Read More\n\none\ntwo";
        assert_eq!(lyrics(&page(words)), "one\ntwo");
    }

    #[test]
    fn knows_pages_without_lyrics() {
        let none = "Lyrics for this song have yet to be released. Please check back.";
        assert_eq!(read(&page(none)), Found::NoLyrics);
        assert_eq!(read(&page("")), Found::NoLyrics);
        let words = lyrics(&page("This song is an instrumental"));
        assert_eq!(words, INSTRUMENTAL);
        let search = Copied {
            text: "Search lyrics & more\nnight bus\nSongs\nNight Bus\nNeon Coast\nAbout\n".into(),
            address: Some("https://genius.com/search?q=night+bus".into()),
        };
        assert_eq!(read(&search), Found::NoLyrics);
    }

    #[test]
    fn leaves_other_copies_alone() {
        let copied = |text: &str, address: Option<&str>| Copied {
            text: text.into(),
            address: address.map(Into::into),
        };
        let words = "one\ntwo\nthree\nfour";
        assert_eq!(read(&copied("hunter2", None)), Found::Other);
        assert_eq!(read(&copied(words, None)), Found::Other);
        for other in [
            "https://genius.com.example.org/",
            "https://example.org/genius.com",
        ] {
            assert_eq!(read(&copied(words, Some(other))), Found::Other);
        }
        let there = copied(words, Some("https://genius.com/a-lyrics"));
        assert_eq!(read(&there), Found::Lyrics(words.into(), None));
        let headed = format!("[Chorus]\n{words}");
        assert_eq!(
            read(&copied(&headed, None)),
            Found::Lyrics(headed.clone(), None)
        );
    }

    #[test]
    fn notices_the_wrong_song() {
        assert!(may_be("whore (August 2024)", "whore"));
        assert!(may_be("Night Bus 🩸", "neon coast - night bus (prod. x)"));
        assert!(may_be("🩸", "anything"));
        assert!(!may_be("Creep", "Night Bus"));
        assert!(!may_be("In My Head", "So It Is"));
    }
}
