//! Keyboard control in the terminal, until there is a real UI.

use std::io::{stdout, Write};
use std::time::Duration;

use anyhow::Result;
use crossterm::cursor::{Hide, MoveToColumn, Show};
use crossterm::event::{poll, read, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, Clear, ClearType, DisableLineWrap, EnableLineWrap,
};
use crossterm::{execute, queue};

use crate::db::Track;
use crate::player::{Command, Mix, Player, State, Status};
use crate::{clock, memory};

const VOLUME_STEP: u8 = 5;
const SEEK_STEP: i64 = 5;

/// Puts the terminal back to normal however playback ends.
struct RawMode;

impl RawMode {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        execute!(stdout(), Hide, DisableLineWrap)?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = execute!(
            stdout(),
            MoveToColumn(0),
            Clear(ClearType::CurrentLine),
            EnableLineWrap,
            Show
        );
        let _ = disable_raw_mode();
    }
}

pub fn play(tracks: Vec<Track>, shuffled: bool, volume: u8) -> Result<()> {
    println!("{} in queue", crate::count(tracks.len()));
    println!("space pause   n/p next/previous   \u{2190}/\u{2192} seek   \u{2191}/\u{2193} volume   s shuffle   q quit\n");

    let raw = RawMode::enter()?;
    let player = Player::new(volume, Mix::default(), Default::default(), || {});
    player.send(Command::Play {
        tracks,
        start: None,
        shuffled,
        paused: false,
    });
    let mut shown = None;
    loop {
        let status = player.status();
        for message in &status.messages {
            print_line(message)?;
        }
        if status.state == State::Finished {
            break;
        }
        if let Some(track) = status.current() {
            if shown != Some(status.track) {
                shown = Some(status.track);
                print_line(&label(track))?;
            }
            draw(&status, track)?;
        }

        if poll(Duration::from_millis(250))? {
            if let Event::Key(key) = read()? {
                if key.kind != KeyEventKind::Release && !handle(key, &player, &status) {
                    break;
                }
            }
        }
    }
    drop(player);
    // Gives the engine time to fade out.
    std::thread::sleep(Duration::from_millis(50));
    drop(raw);
    Ok(())
}

/// Returns false when it is time to quit.
fn handle(key: KeyEvent, player: &Player, status: &Status) -> bool {
    let command = match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return false,
        KeyCode::Char('q') | KeyCode::Esc => return false,
        KeyCode::Char(' ') => Command::TogglePause,
        KeyCode::Char('n') => Command::Next,
        KeyCode::Char('p') => Command::Previous,
        KeyCode::Char('s') => Command::ToggleShuffle,
        KeyCode::Right => Command::SeekBy(SEEK_STEP),
        KeyCode::Left => Command::SeekBy(-SEEK_STEP),
        KeyCode::Up => Command::SetVolume((status.volume + VOLUME_STEP).min(100)),
        KeyCode::Down => Command::SetVolume(status.volume.saturating_sub(VOLUME_STEP)),
        _ => return true,
    };
    player.send(command);
    // Lets the engine react, so the next redraw shows the result.
    std::thread::sleep(Duration::from_millis(20));
    true
}

fn print_line(text: &str) -> Result<()> {
    let mut out = stdout();
    queue!(out, MoveToColumn(0), Clear(ClearType::CurrentLine))?;
    write!(out, "{text}\r\n")?;
    Ok(out.flush()?)
}

fn draw(status: &Status, track: &Track) -> Result<()> {
    let mut out = stdout();
    let state = match status.state {
        State::Loading | State::Idle => "loading",
        State::Paused => "paused ",
        State::Playing | State::Finished => "playing",
    };
    let position = clock(status.position.as_millis() as i64);
    let length = track.duration_ms.map_or("?:??".into(), clock);
    queue!(out, MoveToColumn(0), Clear(ClearType::CurrentLine))?;
    write!(
        out,
        "  {state}  {position} / {length}   vol {}%",
        status.volume
    )?;
    if status.shuffled {
        write!(out, "   shuffle")?;
    }
    if let Some(bytes) = memory::used() {
        write!(out, "   RAM {:.1} MB", bytes as f64 / 1048576.0)?;
    }
    Ok(out.flush()?)
}

fn label(track: &Track) -> String {
    let artist = track.artist.as_deref().unwrap_or("Unknown artist");
    // Tags can hold anything, and control characters would garble the terminal.
    format!("{artist} - {}", track.title).replace(char::is_control, " ")
}
