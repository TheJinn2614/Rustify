//! How songs sound: even volume, crossfade, the equalizer and the sleep timer. Also the song on
//! the user's Discord profile.

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use slint::{Model, ModelRc, Timer, VecModel};

use super::catalogue::artist_name;
use super::{run_while, send_to_app, ui, App, Dialog};
use crate::db::{Library, Track};
use crate::discord::{self, Activity, Discord, Line, News};
use crate::equalizer::{self, Bands, BANDS, FLAT, PRESETS, RANGE};
use crate::loudness::{Level, Leveler, Levels};
use crate::player::{Command, State};
use crate::settings::Loudness;
use crate::{covers, online};

/// How long the music takes to fade away before the sleep timer stops it.
const DRIFT_OFF: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Default, PartialEq)]
enum Sleep {
    #[default]
    Off,
    /// Stops then. Set for this many minutes.
    At(Instant, i32),
    EndOfSong,
}

pub struct SoundView {
    levels: Arc<Levels>,
    leveler: Leveler,
    /// The points of the equalizer as the interface shows them.
    points: Rc<VecModel<f32>>,
    sleep: Sleep,
    clock: Timer,
    fade: Timer,
    discord: Option<Discord>,
    /// The current song and the address of its cover, if that is known.
    link: Option<(i64, Option<String>)>,
    /// Whether an address is being looked up.
    looking: bool,
    /// Songs where that failed just now.
    missed: Vec<i64>,
}

impl SoundView {
    pub fn new(library: &Library) -> Self {
        let levels = Arc::<Levels>::default();
        for (id, mtime, level) in library.levels().unwrap_or_default() {
            levels.put(id, mtime, level);
        }
        let leveler = Leveler::new(levels.clone(), |id, mtime, level| {
            send_to_app(move |app| app.measured(id, mtime, level));
        });
        Self {
            levels,
            leveler,
            points: Rc::new(VecModel::from(FLAT.to_vec())),
            sleep: Sleep::Off,
            clock: Timer::default(),
            fade: Timer::default(),
            discord: None,
            link: None,
            looking: false,
            missed: Vec::new(),
        }
    }

    pub fn levels(&self) -> Arc<Levels> {
        self.levels.clone()
    }
}

impl App {
    pub(super) fn start_sound(&mut self) {
        let state = self.state();
        state.set_eq_points(ModelRc::from(self.sound.points.clone()));
        let places: Vec<f32> = (0..BANDS).map(equalizer::place).collect();
        state.set_eq_places(ModelRc::from(Rc::new(VecModel::from(places))));
        self.show_sound();
        self.show_discord();
        self.equalize();
        self.join_discord();
        self.measure_library();
    }

    /// Puts the settings on screen.
    fn show_sound(&self) {
        let sound = &self.settings.sound;
        let state = self.state();
        state.set_even_volume(sound.even);
        state.set_loudness(match sound.loudness {
            Loudness::Quiet => ui::Loudness::Quiet,
            Loudness::Normal => ui::Loudness::Normal,
            Loudness::Loud => ui::Loudness::Loud,
        });
        state.set_crossfade(sound.crossfade as i32);
        state.set_keep_albums(sound.keep_albums);
        state.set_equalizer(sound.equalizer);
    }

    /// Takes over what the user changed on screen.
    pub(super) fn sound_changed(&mut self) {
        let state = self.state();
        let (even, loudness) = (state.get_even_volume(), state.get_loudness());
        let (crossfade, keep_albums) = (state.get_crossfade(), state.get_keep_albums());
        let equalizer = state.get_equalizer();
        let sound = &mut self.settings.sound;
        let evened = even && !sound.even;
        sound.even = even;
        sound.loudness = match loudness {
            ui::Loudness::Quiet => Loudness::Quiet,
            ui::Loudness::Normal => Loudness::Normal,
            ui::Loudness::Loud => Loudness::Loud,
        };
        sound.crossfade = crossfade.clamp(0, 12) as u8;
        sound.keep_albums = keep_albums;
        sound.equalizer = equalizer;
        self.player.send(Command::SetMix(sound.mix()));
        if evened {
            self.measure_library();
        }
        self.show_measured();
        self.equalize();
        self.save_soon();
    }

    // ---- Even volume ----

    /// Measures whatever isn't yet, the newest songs first.
    pub(super) fn measure_library(&self) {
        if self.settings.sound.even {
            let unknown = |track: &&Track| !track.missing && !self.sound.levels.is_settled(track);
            let tracks = self.catalogue.tracks().iter().filter(unknown);
            let mut tracks: Vec<Track> = tracks.cloned().collect();
            tracks.sort_by_key(|track| track.added_at);
            if !tracks.is_empty() {
                self.sound.leveler.measure(tracks);
            }
        }
        self.show_measured();
    }

    fn measured(&mut self, id: i64, mtime: i64, level: Option<Level>) {
        // One that was deleted meanwhile has nowhere to go, which is fine.
        let _ = self.library.save_level(id, mtime, level);
        if self.show_measured() == 0 {
            self.tidy_soon();
        }
    }

    /// Shows how far it is, and returns how many are left.
    fn show_measured(&self) -> usize {
        let tracks = self.catalogue.tracks().iter().filter(|t| !t.missing);
        let (mut all, mut left) = (0, 0);
        for track in tracks {
            all += 1;
            left += usize::from(!self.sound.levels.is_settled(track));
        }
        self.state()
            .set_measured(if left == 0 || !self.settings.sound.even {
                "".into()
            } else {
                format!("Measured {} of {} songs", all - left, all).into()
            });
        left
    }

    // ---- Equalizer ----

    /// The list that is playing, if it can have a sound of its own.
    fn own_list(&self) -> Option<&str> {
        let kinds = ["playlist:", "album:", "artist:"];
        let can = self.list == "liked" || kinds.iter().any(|kind| self.list.starts_with(kind));
        can.then_some(self.list.as_str())
    }

    fn bands(&self) -> &Bands {
        let sound = &self.settings.sound;
        let own = self.own_list().and_then(|list| sound.lists.get(list));
        own.unwrap_or(&sound.bands)
    }

    fn bands_mut(&mut self) -> &mut Bands {
        let list = self.own_list().map(str::to_string);
        let sound = &mut self.settings.sound;
        match list.and_then(|list| sound.lists.get_mut(&list)) {
            Some(own) => own,
            None => &mut sound.bands,
        }
    }

    /// Makes the equalizer sound and look as it is set for what is playing.
    pub(super) fn equalize(&self) {
        let bands = *self.bands();
        let on = self.settings.sound.equalizer;
        self.player.tone().set(if on { &bands } else { &FLAT });

        for (i, &band) in bands.iter().enumerate() {
            if self.sound.points.row_data(i) != Some(band) {
                self.sound.points.set_row_data(i, band);
            }
        }
        let state = self.state();
        state.set_eq_curve(equalizer::curve(&bands).into());
        let own = &self.settings.sound.presets;
        let built_in = PRESETS.iter().map(|(name, preset)| (*name, preset, false));
        let presets = built_in.chain(
            own.iter()
                .map(|(name, preset)| (name.as_str(), preset, true)),
        );
        let presets = presets.map(|(name, preset, own)| ui::EqPreset {
            name: name.into(),
            own,
            selected: *preset == bands,
        });
        state.set_eq_presets(ModelRc::from(Rc::new(presets.collect::<VecModel<_>>())));
        let list = self.own_list();
        state.set_eq_list(list.map_or("".into(), |_| self.source.as_str().into()));
        let has_own = list.is_some_and(|list| self.settings.sound.lists.contains_key(list));
        state.set_eq_list_own(has_own);
    }

    pub(super) fn move_band(&mut self, band: usize, decibels: f32) {
        let Some(point) = self.bands_mut().get_mut(band) else {
            return;
        };
        // Half steps, which also makes the middle easy to find.
        *point = (decibels.clamp(-RANGE, RANGE) * 2.0).round() / 2.0;
        self.equalizer_touched();
    }

    pub(super) fn pick_preset(&mut self, name: &str, own: bool) {
        let built_in = PRESETS.iter().find(|(other, _)| !own && *other == name);
        let preset = built_in.map(|(_, bands)| bands);
        let preset = preset.or_else(|| self.settings.sound.presets.get(name));
        if let Some(&bands) = preset {
            *self.bands_mut() = bands;
            self.equalizer_touched();
        }
    }

    /// Whoever changes it wants to hear it.
    fn equalizer_touched(&mut self) {
        self.settings.sound.equalizer = true;
        self.state().set_equalizer(true);
        self.equalize();
        self.save_soon();
    }

    pub(super) fn ask_preset_name(&mut self) {
        self.ask_dialog(Dialog::Preset);
    }

    pub(super) fn save_preset(&mut self, name: &str) {
        let name = if name.is_empty() { "My sound" } else { name };
        let bands = *self.bands();
        self.settings.sound.presets.insert(name.into(), bands);
        self.equalize();
        self.save_soon();
    }

    pub(super) fn delete_preset(&mut self, name: &str) {
        self.settings.sound.presets.remove(name);
        self.equalize();
        self.save_soon();
    }

    /// Gives the list that is playing a sound of its own, starting from the current one, or takes
    /// it away again.
    pub(super) fn toggle_own_sound(&mut self) {
        let Some(list) = self.own_list().map(str::to_string) else {
            return;
        };
        let bands = self.settings.sound.bands;
        let lists = &mut self.settings.sound.lists;
        if lists.remove(&list).is_none() {
            lists.insert(list, bands);
        }
        self.equalize();
        self.save_soon();
    }

    // ---- Sleep timer ----

    /// Stops the music after some minutes, or at the end of the song with -1. 0 turns it off.
    pub(super) fn set_sleep(&mut self, minutes: i32) {
        self.sound.sleep = match minutes {
            0 => Sleep::Off,
            ..=-1 => Sleep::EndOfSong,
            _ => {
                let length = Duration::from_secs(minutes as u64 * 60);
                Sleep::At(Instant::now() + length, minutes)
            }
        };
        let end_of_song = self.sound.sleep == Sleep::EndOfSong;
        self.player.send(Command::StopAfter(end_of_song));
        self.player.send(Command::SetFade(1.0));
        self.sleep_on();
    }

    fn sleep_on(&mut self) {
        let left = match self.sound.sleep {
            Sleep::At(at, _) => Some(at.saturating_duration_since(Instant::now())),
            _ => None,
        };
        if left.is_some_and(|left| left.is_zero()) {
            self.player.send(Command::SetPaused(true));
            self.player.send(Command::SetFade(1.0));
            self.sound.sleep = Sleep::Off;
        } else if let Some(left) = left.filter(|&left| left < DRIFT_OFF) {
            let part = left.as_secs_f32() / DRIFT_OFF.as_secs_f32();
            self.player.send(Command::SetFade(part.powf(1.5)));
        }
        let state = self.state();
        let (choice, text) = match self.sound.sleep {
            Sleep::Off => (0, String::new()),
            Sleep::EndOfSong => (-1, "after this song".into()),
            Sleep::At(_, minutes) => {
                let seconds = left.unwrap_or_default().as_secs();
                let text = match seconds {
                    0..60 => format!("in {} s", seconds + 1),
                    _ => format!("in {} min", seconds.div_ceil(60)),
                };
                (minutes, text)
            }
        };
        state.set_sleep_choice(choice);
        if state.get_sleep_left() != text.as_str() {
            state.set_sleep_left(text.into());
        }
        let waiting = matches!(self.sound.sleep, Sleep::At(..));
        let fading = left.is_some_and(|left| left < DRIFT_OFF) && waiting;
        run_while(waiting && !fading, &self.sound.clock, 1000, App::sleep_on);
        run_while(fading, &self.sound.fade, 50, App::sleep_on);
    }

    /// The song it waited for is over.
    pub(super) fn check_sleep(&mut self, state: State) {
        if state == State::Finished && self.sound.sleep == Sleep::EndOfSong {
            self.set_sleep(0);
        }
    }

    // ---- Discord ----

    fn show_discord(&self) {
        let discord = &self.settings.discord;
        let state = self.state();
        state.set_discord(discord.on);
        state.set_discord_line(match discord.line {
            Line::Song => ui::DiscordLine::Song,
            Line::Artist => ui::DiscordLine::Artist,
            Line::App => ui::DiscordLine::App,
        });
        state.set_discord_hide(discord.hide_song);
        state.set_discord_keep(discord.keep_paused);
    }

    pub(super) fn discord_changed(&mut self) {
        let state = self.state();
        let (on, line) = (state.get_discord(), state.get_discord_line());
        let (hide_song, keep_paused) = (state.get_discord_hide(), state.get_discord_keep());
        let discord = &mut self.settings.discord;
        let rejoin = on != discord.on;
        discord.on = on;
        discord.line = match line {
            ui::DiscordLine::Song => Line::Song,
            ui::DiscordLine::Artist => Line::Artist,
            ui::DiscordLine::App => Line::App,
        };
        discord.hide_song = hide_song;
        discord.keep_paused = keep_paused;
        if rejoin {
            self.join_discord();
        }
        self.tell_discord();
        self.save_soon();
    }

    fn join_discord(&mut self) {
        // Dropping the old one takes the song off the profile.
        self.sound.discord = None;
        if self.settings.discord.on {
            self.sound.discord = Some(Discord::new(discord::APP, |news| {
                let text = match news {
                    News::Shown => "On your profile now".into(),
                    News::Quiet => "Connected, waiting for music".into(),
                    News::Away => "Waiting for Discord to start".into(),
                    News::Refused(why) => format!("Discord won't show this song: {why}"),
                };
                send_to_app(move |app| app.state().set_discord_state(text.into()));
            }));
        }
        self.state().set_discord_state("".into());
    }

    /// Tells Discord about the current song. It ignores what it already knows.
    pub(super) fn tell_discord(&mut self) {
        if self.sound.discord.is_none() {
            return;
        }
        self.want_cover_link();
        let settings = &self.settings.discord;
        let playing = self.state().get_playing();
        let track = self.current.as_ref();
        let track = track.filter(|_| playing || settings.keep_paused);
        let activity = track.map(|track| {
            let length = Duration::from_millis(track.duration_ms.unwrap_or(0).max(0) as u64);
            let start = SystemTime::now() - self.player.position();
            let times = (playing && !length.is_zero()).then(|| (start, start + length));
            if settings.hide_song {
                return Activity {
                    title: "Music".into(),
                    artist: String::new(),
                    album: String::new(),
                    cover: None,
                    times: None,
                    line: Line::App,
                };
            }
            let link = self.sound.link.as_ref().filter(|(id, _)| *id == track.id);
            Activity {
                title: track.title.clone(),
                artist: artist_name(track).into(),
                album: track.album.clone().unwrap_or_default(),
                cover: link.and_then(|(_, link)| link.clone()),
                times,
                line: settings.line,
            }
        });
        if let Some(discord) = &self.sound.discord {
            discord.show(activity);
        }
    }

    /// Finds out where the current song's cover is on the internet, as Discord can't show one
    /// that is only on this computer. Then the next one's, so it is there when that begins.
    fn want_cover_link(&mut self) {
        let Some(current) = self.current.clone() else {
            return;
        };
        if self.sound.link.as_ref().map(|(id, _)| *id) != Some(current.id) {
            let known = self.library.cover_link(current.id).ok().flatten();
            let link = known.filter(|link| !link.is_empty());
            self.sound.link = Some((current.id, link));
            self.sound.missed.clear();
        }
        if self.sound.looking || !self.settings.find_covers || self.settings.discord.hide_song {
            return;
        }
        let songs = [Some(current), self.next_up.clone()];
        let unknown = songs.into_iter().flatten().find(|track| {
            !self.sound.missed.contains(&track.id)
                && matches!(self.library.cover_link(track.id), Ok(None))
        });
        let Some((track, artist)) = unknown.and_then(|t| t.artist.clone().map(|a| (t, a))) else {
            return;
        };
        self.sound.looking = true;
        let source = self.library.source_of(track.id).ok().flatten();
        let file = self.covers.worker().file(&track);
        std::thread::spawn(move || {
            let length = track.duration_ms.map(|ms| ms.max(0) as u64);
            let found = online::Client::default().cover_address(
                (&track.title, &artist),
                length.map(Duration::from_millis),
                source.as_deref(),
                |picture| {
                    file.as_ref()
                        .is_none_or(|file| covers::is_same(file, picture))
                },
            );
            send_to_app(move |app| {
                app.sound.looking = false;
                match found {
                    Ok(link) => {
                        let text = link.as_deref().unwrap_or_default();
                        let _ = app.library.save_cover_link(track.id, text);
                        let current = app.sound.link.as_mut();
                        if let Some(current) = current.filter(|(id, _)| *id == track.id) {
                            current.1 = link;
                        }
                    }
                    // Without a connection it is tried again with the next song.
                    Err(_) => app.sound.missed.push(track.id),
                }
                app.tell_discord();
            });
        });
    }

    /// A song got another cover.
    pub(super) fn cover_link_outdated(&mut self, track: i64) {
        let _ = self.library.forget_cover_link(track);
        if self.sound.link.as_ref().is_some_and(|(id, _)| *id == track) {
            self.sound.link = None;
            self.tell_discord();
        }
    }
}
