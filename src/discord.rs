//! Shows the current song on the user's Discord profile, like Spotify does.
//!
//! It talks to the Discord app on this computer through a pipe that the app opens for this.
//! Nothing is sent when it isn't running, and there is no account or password involved.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Rustify's own number at Discord, which says whose name and picture to show. Not a secret.
pub const APP: &str = "1588773928627601641";

/// Shown for songs whose cover isn't online.
const LOGO: &str = "https://raw.githubusercontent.com/TheJinn2614/Rustify/main/ui/icon-small.png";

/// Discord takes five changes in 20 seconds. One is left as a reserve.
const MOST: usize = 4;
const WITHIN: Duration = Duration::from_secs(21);
/// Skipping through songs only counts once it is over.
const SETTLE: Duration = Duration::from_millis(400);
/// How often to look whether Discord is running.
const RETRY: Duration = Duration::from_secs(10);
/// How often to say it again. Shows whether Discord is still there, and makes up for a change that
/// it left out because there were too many.
const STILL_THERE: Duration = Duration::from_secs(15);

/// How it is going, for the settings.
#[derive(Clone, Debug, PartialEq)]
pub enum News {
    Shown,
    /// Connected, with nothing to show.
    Quiet,
    /// Discord isn't running.
    Away,
    /// It doesn't want to show the song, for this reason.
    Refused(String),
}

/// What the line under the user's name says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Line {
    #[default]
    Song,
    Artist,
    App,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Activity {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// The address of its cover.
    pub cover: Option<String>,
    /// When the song began and will end, unless it is paused.
    pub times: Option<(SystemTime, SystemTime)>,
    pub line: Line,
}

impl Activity {
    /// The same with times that are a hair later, as Discord doesn't listen to what it has heard
    /// before.
    fn again(&self, by: Duration) -> Self {
        Self {
            times: self.times.map(|(start, end)| (start + by, end + by)),
            ..self.clone()
        }
    }

    fn to_json(&self) -> Value {
        let mut value = json!({
            // Listening
            "type": 2,
            "status_display_type": match self.line {
                Line::App => 0,
                Line::Artist => 1,
                Line::Song => 2,
            },
            "details": fitting(&self.title),
            "assets": { "large_image": self.cover.as_deref().unwrap_or(LOGO) },
        });
        if !self.artist.is_empty() {
            value["state"] = fitting(&self.artist).into();
        }
        // Singles are often their own album, and saying it twice looks like a mistake.
        let (album, title) = (self.album.trim(), self.title.trim());
        if !album.is_empty() && !album.eq_ignore_ascii_case(title) {
            value["assets"]["large_text"] = fitting(&self.album).into();
        }
        if let Some((start, end)) = self.times {
            let ms = |time: SystemTime| {
                let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
                since.as_millis() as u64
            };
            value["timestamps"] = json!({ "start": ms(start), "end": ms(end) });
        }
        value
    }

    /// Whether Discord would show the same. Times worked out anew always differ a little.
    fn is_like(&self, other: &Self) -> bool {
        let near = match (self.times, other.times) {
            (Some((a, _)), Some((b, _))) => {
                let apart = a.duration_since(b).or_else(|_| b.duration_since(a));
                apart.is_ok_and(|apart| apart < Duration::from_millis(1500))
            }
            (a, b) => a.is_none() && b.is_none(),
        };
        let times = other.times;
        near && *other
            == Self {
                times,
                ..self.clone()
            }
    }
}

/// Discord wants between 2 and 128 characters.
fn fitting(text: &str) -> String {
    let mut text: String = text.trim().chars().take(128).collect();
    while text.chars().count() < 2 {
        // Blank, but not trimmed away like a space.
        text.push('\u{2800}');
    }
    text
}

pub struct Discord {
    wishes: Sender<Option<Activity>>,
}

impl Discord {
    /// `app` is the number of the application at Discord. `on_news` hears how it goes.
    pub fn new(app: &str, on_news: impl Fn(News) + Send + 'static) -> Self {
        let (wishes, inbox) = channel();
        let app = app.to_string();
        std::thread::spawn(move || run(&app, inbox, on_news));
        Self { wishes }
    }

    /// None shows nothing.
    pub fn show(&self, activity: Option<Activity>) {
        let _ = self.wishes.send(activity);
    }
}

/// Ends when its `Discord` is dropped. Discord then takes the song off the profile, as the pipe
/// closes.
fn run(app: &str, inbox: Receiver<Option<Activity>>, on_news: impl Fn(News)) {
    let mut wanted: Option<Activity> = None;
    let mut shown: Option<Activity> = None;
    let mut link: Option<Link<File>> = None;
    let mut next_try = Instant::now();
    let mut sent: VecDeque<Instant> = VecDeque::new();
    let mut wished = Instant::now();
    let mut odd = false;
    loop {
        let now = Instant::now();
        let settled = match (&wanted, &shown) {
            (Some(a), Some(b)) => a.is_like(b),
            (a, b) => a.is_none() && b.is_none(),
        };
        let wait = if settled && shown.is_none() {
            None
        } else if settled {
            let since = sent.back().map(|&at| STILL_THERE.saturating_sub(now - at));
            Some(since.unwrap_or_default())
        } else if link.is_none() {
            Some(next_try.saturating_duration_since(now))
        } else {
            let oldest = sent.front().filter(|_| sent.len() >= MOST);
            let rest = oldest.map(|&at| WITHIN.saturating_sub(now - at));
            let settle = SETTLE.saturating_sub(now - wished);
            Some(rest.unwrap_or_default().max(settle))
        };
        let news = match wait {
            None => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(wait) => inbox.recv_timeout(wait),
        };
        match news {
            Ok(activity) => {
                let same = match (&wanted, &activity) {
                    (Some(a), Some(b)) => a.is_like(b),
                    (a, b) => a.is_none() && b.is_none(),
                };
                if !same {
                    wished = Instant::now();
                    wanted = activity;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }

        if link.is_none() {
            link = pipe().and_then(|pipe| Link::open(pipe, app).ok());
            if link.is_none() {
                on_news(News::Away);
            }
            next_try = Instant::now() + RETRY;
            continue;
        }
        if let Some(open) = &mut link {
            if sent.len() >= MOST {
                sent.pop_front();
            }
            sent.push_back(Instant::now());
            odd = !odd;
            let by = Duration::from_millis(if odd { 40 } else { 0 });
            let now = wanted.as_ref().map(|wanted| wanted.again(by));
            match open.show(now.as_ref()) {
                Ok(refusal) => {
                    on_news(match refusal {
                        Some(why) => News::Refused(why),
                        None if wanted.is_some() => News::Shown,
                        None => News::Quiet,
                    });
                    shown = wanted.clone();
                }
                Err(_) => {
                    // Discord was closed, which also took the song away. It may be back already.
                    (link, shown) = (None, None);
                    next_try = Instant::now();
                    sent.clear();
                }
            }
        }
    }
}

/// Discord's pipe, if it is running. A second copy of it has the next number.
fn pipe() -> Option<File> {
    (0..10).find_map(|number| {
        let path = format!(r"\\.\pipe\discord-ipc-{number}");
        OpenOptions::new().read(true).write(true).open(path).ok()
    })
}

const HELLO: u32 = 0;
const MESSAGE: u32 = 1;
const CLOSE: u32 = 2;
const PING: u32 = 3;
const PONG: u32 = 4;

/// An open connection. Every message has a kind, a length and then JSON.
struct Link<S> {
    stream: S,
    count: u64,
}

impl<S: Read + Write> Link<S> {
    fn open(stream: S, app: &str) -> Result<Self> {
        let mut link = Self { stream, count: 0 };
        link.write(HELLO, &json!({ "v": 1, "client_id": app }))?;
        let reply = link.read()?;
        ensure!(reply["evt"] == "READY", "Discord refused: {reply}");
        Ok(link)
    }

    /// Returns why Discord won't show it, if it says so.
    fn show(&mut self, activity: Option<&Activity>) -> Result<Option<String>> {
        self.count += 1;
        let nonce = self.count.to_string();
        let request = json!({
            "cmd": "SET_ACTIVITY",
            "args": {
                "pid": std::process::id(),
                "activity": activity.map(Activity::to_json),
            },
            "nonce": nonce,
        });
        self.write(MESSAGE, &request)?;
        // Other news may come in before the answer.
        loop {
            let reply = self.read()?;
            if reply["nonce"] == nonce.as_str() {
                let refused = reply["evt"] == "ERROR";
                let why = reply["data"]["message"]
                    .as_str()
                    .unwrap_or("no reason given");
                return Ok(refused.then(|| why.to_string()));
            }
        }
    }

    fn write(&mut self, kind: u32, value: &Value) -> Result<()> {
        let text = value.to_string();
        // In one go, as the other side takes each write for a whole message.
        let mut message = Vec::with_capacity(text.len() + 8);
        message.extend(kind.to_le_bytes());
        message.extend((text.len() as u32).to_le_bytes());
        message.extend(text.as_bytes());
        self.stream.write_all(&message)?;
        Ok(self.stream.flush()?)
    }

    fn read(&mut self) -> Result<Value> {
        loop {
            let mut head = [0; 8];
            self.stream.read_exact(&mut head)?;
            let [kind, length] = [&head[..4], &head[4..]]
                .map(|part| u32::from_le_bytes([part[0], part[1], part[2], part[3]]));
            ensure!(length < 1 << 20, "not Discord");
            let mut text = vec![0; length as usize];
            self.stream.read_exact(&mut text)?;
            let value: Value = serde_json::from_slice(&text).context("not Discord")?;
            match kind {
                PING => self.write(PONG, &value)?,
                CLOSE => bail!("Discord hung up: {value}"),
                _ => return Ok(value),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Says what it was told to and keeps what it hears.
    struct Fake {
        says: Cursor<Vec<u8>>,
        heard: Vec<u8>,
    }

    impl Read for Fake {
        fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
            self.says.read(into)
        }
    }

    impl Write for Fake {
        fn write(&mut self, from: &[u8]) -> std::io::Result<usize> {
            self.heard.extend(from);
            Ok(from.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn message(kind: u32, text: &str) -> Vec<u8> {
        let length = text.len() as u32;
        [&kind.to_le_bytes(), &length.to_le_bytes(), text.as_bytes()].concat()
    }

    fn song() -> Activity {
        let start = UNIX_EPOCH + Duration::from_millis(5000);
        Activity {
            title: "i".into(),
            artist: "Neon Coast".into(),
            album: String::new(),
            cover: None,
            times: Some((start, start + Duration::from_secs(200))),
            line: Line::Song,
        }
    }

    #[test]
    fn speaks_discords_language() -> Result<()> {
        let says = [
            message(1, r#"{"cmd":"DISPATCH","evt":"READY"}"#),
            message(3, r#"{"a":1}"#),
            message(1, r#"{"cmd":"OTHER"}"#),
            message(1, r#"{"cmd":"SET_ACTIVITY","nonce":"1"}"#),
            message(1, r#"{"evt":"ERROR","data":{"message":"no"},"nonce":"2"}"#),
        ];
        let fake = Fake {
            says: Cursor::new(says.concat()),
            heard: Vec::new(),
        };
        let mut link = Link::open(fake, "123")?;
        assert_eq!(link.show(Some(&song()))?, None);
        assert_eq!(link.show(Some(&song()))?, Some("no".into()));
        // Nothing more to read, as when Discord quits.
        assert!(link.show(None).is_err());

        let mut heard = link.stream.heard.as_slice();
        let mut next = || {
            let (head, rest) = heard.split_at(8);
            let length = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
            let (text, rest) = rest.split_at(length);
            heard = rest;
            (head[0], serde_json::from_slice::<Value>(text).unwrap())
        };
        assert_eq!(next(), (0, json!({ "v": 1, "client_id": "123" })));
        let (kind, request) = next();
        assert_eq!(kind, 1);
        let activity = &request["args"]["activity"];
        assert_eq!(activity["details"], "i\u{2800}");
        assert_eq!(activity["type"], 2);
        let album = |album: &str| {
            let song = Activity {
                title: "Night Bus".into(),
                album: album.into(),
                ..song()
            };
            song.to_json()["assets"]["large_text"].clone()
        };
        assert_eq!(album("night bus"), Value::Null);
        assert_eq!(album("Harbour"), "Harbour");
        assert_eq!(
            activity["timestamps"],
            json!({ "start": 5000, "end": 205_000 })
        );
        assert_eq!(next(), (4, json!({ "a": 1 })));
        next();
        assert_eq!(next().1["args"]["activity"], Value::Null);
        Ok(())
    }

    #[test]
    fn only_bothers_discord_with_real_changes() {
        let now = song();
        let mut later = song();
        let shift = |by: u64| {
            let (start, end) = now.times.unwrap();
            let by = Duration::from_millis(by);
            Some((start + by, end + by))
        };
        later.times = shift(300);
        assert!(now.is_like(&later));
        later.times = shift(5000);
        assert!(!now.is_like(&later));
        later.times = None;
        assert!(!now.is_like(&later));
        let other = Activity {
            cover: Some("https://example.com/a.jpg".into()),
            ..song()
        };
        assert!(!now.is_like(&other));
    }
}
