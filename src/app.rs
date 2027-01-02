//! Connects the interface to the library, the player and the settings.

mod catalogue;
mod import;
mod lyrics;
mod models;
mod online;
mod sound;
mod stage;
mod visualizer;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use slint::{CloseRequestResponse, ComponentHandle, Image, ModelRc, Timer, TimerMode, VecModel};

use crate::covers::{self, Backdrop, BackdropJob, Covers, Done, Key, Size, Source};
use crate::db::{Library, Track};
use crate::media::{MediaControls, Request};
use crate::player::{Command, Player, Repeat, State};
use crate::settings::{Background, Settings, Side, Sort};
use crate::theme::{self, Look, Rgb, Theme};
use crate::{clock, data_dir, memory, scanner, update, volume, window};
use catalogue::{artist_name, summary, Catalogue};
use import::Importer;
use lyrics::LyricsView;
use models::{CardItem, CardModel, CoverStore, SongModel};
use online::Online;
use sound::SoundView;
use stage::StageView;
use visualizer::Visualizer;

// The interface code Slint generates.
#[allow(clippy::all)]
mod ui {
    slint::include_modules!();
}

/// A song counts as played after this long.
const PLAYED_AFTER: Duration = Duration::from_secs(20);
/// Longer than any fade between two pictures.
const FADED_OUT: Duration = Duration::from_secs(2);
/// How long after something big the RAM it used is given back.
const CALM: Duration = Duration::from_secs(6);
/// How long ending normally may take.
const QUIT_LIMIT: Duration = Duration::from_secs(3);
const TOAST_TIME: Duration = Duration::from_secs(4);

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `action` with the app, on the interface's thread.
fn with_app(action: impl FnOnce(&mut App)) {
    APP.with_borrow_mut(|app| {
        if let Some(app) = app {
            action(app);
        }
    });
}

/// The same, from any thread.
fn send_to_app(action: impl FnOnce(&mut App) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_app(action));
}

/// Saves everything and ends the program.
///
/// An installer that wants it gone closes all of its windows at once, even the hidden one that
/// passes on the request to quit. The program then went on without a window, so it makes sure.
fn quit() {
    APP.with(|app| {
        if let Some(app) = app
            .try_borrow_mut()
            .ok()
            .as_deref_mut()
            .and_then(Option::as_mut)
        {
            app.save();
        }
    });
    let _ = slint::quit_event_loop();
    std::thread::spawn(|| {
        std::thread::sleep(QUIT_LIMIT);
        std::process::exit(0);
    });
}

pub fn run() -> Result<()> {
    window::name_process();
    if window::show_running_app() {
        return Ok(());
    }

    let data = data_dir()?;
    std::fs::create_dir_all(&data)?;
    let settings = Settings::load(&data.join("settings.toml"));
    let frosted = choose_renderer()?;

    let app = App::new(data, settings)?;
    app.ui.global::<ui::Theme>().set_frosted(frosted);
    let window = app.ui.clone_strong();
    APP.set(Some(app));
    with_app(App::start);
    window.show()?;
    // The title bar can only be coloured once the window exists.
    Timer::single_shot(Duration::from_millis(50), || {
        with_app(|app| app.colour_title_bar())
    });
    slint::run_event_loop_until_quit()?;

    with_app(|app| {
        app.save();
        app.online.shut_down();
        app.importer.shut_down();
    });
    APP.set(None);
    Ok(())
}

/// Returns whether the renderer can draw frosted glass. Falls back to one that can't.
fn choose_renderer() -> Result<bool> {
    let select = |name: &str| {
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name(name.into())
            .select()
    };
    if cfg!(feature = "glass") && select("skia").is_ok() {
        return Ok(true);
    }
    select("femtovg")?;
    Ok(false)
}

/// A question about a playlist that the interface is asking right now.
enum Dialog {
    /// Creates a playlist with these songs in it.
    New(Vec<i64>),
    Rename(i64),
    /// Keeps the equalizer as it is under a name.
    Preset,
    Delete(i64),
}

/// The open right-click menu.
struct Menu {
    target: String,
    /// Set for a song in the open list, which then plays from there.
    row: Option<usize>,
    /// Set for a song in the queue: its index in the player's track list.
    queue_index: Option<usize>,
    /// What it is about, as track IDs.
    songs: Vec<i64>,
    entries: Vec<ui::MenuEntry>,
}

struct App {
    ui: ui::MainWindow,
    tray: Option<ui::Tray>,
    data: PathBuf,
    settings: Settings,
    themes: Vec<(String, Theme, bool)>,
    theme: Theme,
    theme_changed: Option<SystemTime>,
    song_accent: Option<Rgb>,
    title_bar: Rgb,
    /// The average colour of the background.
    surroundings: Rgb,
    fade_backdrop: bool,
    /// Lets go of the background that faded out.
    backdrop_timer: Timer,
    tidy_timer: Timer,
    was_visible: bool,

    library: Library,
    catalogue: Catalogue,
    player: Player,
    covers: Rc<CoverStore>,
    /// Missing if Windows wouldn't give us any, which leaves only the media keys dead.
    media: Option<MediaControls>,
    visualizer: Visualizer,

    online: Online,
    importer: Importer,
    stage: StageView,
    lyrics: LyricsView,
    sound: SoundView,
    /// Waiting for the user to copy them.
    wanted_lyrics: Option<lyrics::Wanted>,
    /// The song whose lyrics are being given their times.
    syncing: Option<i64>,

    songs: Rc<SongModel>,
    queue: Rc<SongModel>,
    side_cards: Rc<CardModel>,
    quick_cards: Rc<CardModel>,
    recent_cards: Rc<CardModel>,
    album_cards: Rc<CardModel>,
    /// Whose cover heads the open list.
    list_card: Option<CardItem>,
    /// What the open dialog will do.
    dialog: Option<Dialog>,
    menu: Option<Menu>,

    history: Vec<String>,
    history_at: usize,
    current: Option<Track>,
    next_up: Option<Track>,
    /// The name of the list that is playing, such as a playlist's.
    source: String,
    /// What it is, such as `playlist:3`. Empty if it isn't a page of its own.
    list: String,
    /// Whether the current song was already counted as played.
    counted: bool,
    volume_before_mute: u8,

    progress_timer: Timer,
    visualizer_timer: Timer,
    slow_timer: Timer,
    save_timer: Timer,
    toast_timer: Timer,
    copy_timer: Timer,
}

impl App {
    fn new(data: PathBuf, settings: Settings) -> Result<Self> {
        let library =
            Library::open(&data.join("library.db")).context("could not open the library")?;
        let catalogue = Catalogue::load(&library)?;
        let ui = ui::MainWindow::new().context("could not open a window")?;

        let covers = Rc::new(CoverStore::new(Covers::new(
            data.join("covers"),
            settings.find_covers,
            |done| send_to_app(|app| app.cover_done(done)),
        )));

        // The engine may report several changes before the interface gets to look.
        let waiting = Arc::new(AtomicBool::new(false));
        let sound = SoundView::new(&library);
        let (mix, levels) = (settings.sound.mix(), sound.levels());
        let player = Player::new(settings.volume, mix, levels, move || {
            if !waiting.swap(true, Ordering::AcqRel) {
                let waiting = waiting.clone();
                send_to_app(move |app| {
                    waiting.store(false, Ordering::Release);
                    app.refresh();
                });
            }
        });

        let online = Online::new(&data);
        let theme = theme::built_in().remove(0).1;
        let cards = |size| Rc::new(CardModel::new(covers.clone(), size));
        Ok(Self {
            tray: None,
            themes: Vec::new(),
            theme,
            theme_changed: None,
            song_accent: None,
            title_bar: Rgb::default(),
            surroundings: Rgb::default(),
            fade_backdrop: false,
            backdrop_timer: Timer::default(),
            tidy_timer: Timer::default(),
            was_visible: true,
            songs: Rc::new(SongModel::new(covers.clone(), true)),
            queue: Rc::new(SongModel::new(covers.clone(), false)),
            side_cards: cards(Size::Small),
            quick_cards: cards(Size::Small),
            recent_cards: cards(Size::Large),
            album_cards: cards(Size::Large),
            list_card: None,
            dialog: None,
            menu: None,
            media: None,
            history: vec!["home".into()],
            history_at: 0,
            current: None,
            next_up: None,
            source: String::new(),
            list: String::new(),
            counted: false,
            volume_before_mute: settings.volume.max(10),
            visualizer: Visualizer::new(),
            progress_timer: Timer::default(),
            visualizer_timer: Timer::default(),
            slow_timer: Timer::default(),
            save_timer: Timer::default(),
            toast_timer: Timer::default(),
            copy_timer: Timer::default(),
            stage: StageView::new(),
            lyrics: LyricsView::default(),
            sound,
            wanted_lyrics: None,
            syncing: None,
            importer: Importer::new(online.import_rows()),
            online,
            ui,
            data,
            settings,
            library,
            catalogue,
            player,
            covers,
        })
    }

    fn state(&self) -> ui::App<'_> {
        self.ui.global::<ui::App>()
    }

    fn start(&mut self) {
        let state = self.state();
        state.set_songs(ModelRc::from(self.songs.clone()));
        state.set_queue(ModelRc::from(self.queue.clone()));
        state.set_library(ModelRc::from(self.side_cards.clone()));
        state.set_quick(ModelRc::from(self.quick_cards.clone()));
        state.set_recent(ModelRc::from(self.recent_cards.clone()));
        state.set_albums(ModelRc::from(self.album_cards.clone()));
        state.set_levels(self.visualizer.model());
        state.set_version(env!("CARGO_PKG_VERSION").into());
        state.set_greeting(greeting(window::local_hour()).into());
        state.set_volume(self.settings.volume as f32 / 100.0);
        state.set_visualizer(self.settings.visualizer);
        state.set_close_to_tray(self.settings.close_to_tray);
        state.set_stage_motion(self.settings.stage_motion);
        state.set_find_covers(self.settings.find_covers);
        state.set_find_lyrics(self.settings.find_lyrics);
        state.set_sync_lyrics(self.settings.sync_lyrics);
        state.set_find_updates(self.settings.find_updates);
        state.set_sidebar_open(self.settings.sidebar_open);
        state.set_sidebar_width(self.settings.sidebar_width.clamp(220.0, 420.0));
        self.show_side();
        self.ui
            .global::<ui::Theme>()
            .set_animations(self.settings.animations);
        self.connect();

        self.load_themes();
        self.use_theme(&self.settings.theme.clone());
        self.show_look();
        self.apply_look(false);
        self.show_library();
        self.show_folders();
        self.update_tray();

        self.start_online();
        self.start_importer();
        self.start_media_controls();
        self.start_sound();
        self.look_for_update();
        self.player.send(Command::SetRepeat(self.settings.repeat));
        let last = self
            .settings
            .last_track
            .and_then(|id| self.catalogue.index_of(id));
        if let Some(last) = last {
            let all = self.catalogue.tracks_for("songs");
            let start = all.iter().position(|&index| index == last);
            self.play(
                ("All songs", "songs"),
                all,
                start,
                self.settings.shuffled,
                true,
            );
        }
        if !self.library.roots().unwrap_or_default().is_empty() {
            self.scan(None, true);
        }
        self.tidy_soon();
    }

    /// Wires up everything the interface can ask for.
    fn connect(&self) {
        let state = self.state();
        macro_rules! on {
            ($($event:ident ( $($arg:ident),* ) => $action:expr;)*) => {
                $(state.$event(move |$($arg),*| {
                    let action: fn(&mut App $(, on!(@any $arg))*) = $action;
                    with_app(|app| action(app $(, $arg)*));
                });)*
            };
            (@any $arg:ident) => { _ };
        }
        on! {
            on_open(section) => |app, section: slint::SharedString| app.open(&section);
            on_back() => |app| app.go(-1);
            on_forward() => |app| app.go(1);
            on_search_online() => |app| app.search_online();
            on_close_online() => |app| {
                app.close_online();
                app.show_search_hint();
            };
            on_download(row) => |app, row: i32| app.download_one(row as usize);
            on_hear_online(row) => |app, row: i32| app.hear_online(row as usize);
            on_download_all() => |app| app.download_list();
            on_retry_result(row) => |app, row: i32| app.retry_result(row as usize);
            on_cancel_download(row) => |app, row: i32| app.cancel_download(row as usize);
            on_retry_download(row) => |app, row: i32| app.retry_download(row as usize);
            on_cancel_downloads() => |app| app.cancel_downloads();
            on_retry_failed() => |app| app.retry_failed();
            on_clear_finished() => |app| app.clear_finished();
            on_play_song(track) => |app, track: i32| app.play_song(track as i64);
            on_toggle_stage(mode) => |app, mode: ui::StageMode| app.toggle_stage(mode);
            on_close_stage() => |app| {
                if app.state().get_stage_fullscreen() {
                    app.set_fullscreen(false);
                } else {
                    app.close_stage();
                }
            };
            on_stir_stage() => |app| app.stir_stage();
            on_toggle_fullscreen() => |app| app.toggle_fullscreen();
            on_seek_lyric(line) => |app, line: i32| app.seek_lyric(line as usize);
            on_find_on_genius() => |app| app.find_on_genius();
            on_stop_waiting() => |app| app.stop_waiting();
            on_edit_lyrics() => |app| app.edit_lyrics();
            on_close_lyrics_editor() => |app| app.close_lyrics_editor();
            on_save_lyrics(text) => |app, text: slint::SharedString| app.save_lyrics(&text);
            on_refuse_lyrics() => |app| app.save_lyrics("");
            on_look_up_lyrics() => |app| app.look_up_lyrics();
            on_start_lyrics_sync() => |app| {
                let anyway = app.state().get_lyrics_sync() == ui::LyricsSync::Unsure;
                app.sync_lyrics(anyway);
            };
            on_undo_lyrics_sync() => |app| app.unsync_lyrics();
            on_open_update() => |app| window::open_page(&app.state().get_update_page());
            on_move_in_list(from, to) => |app, from: i32, to: i32| {
                app.move_in_list(from as usize, to as usize);
            };
            on_narrow_list() => |app| {
                let section = app.section().to_string();
                app.show_list(&section);
            };
            on_open_import() => |app| app.open_import();
            on_begin_import() => |app| app.begin_import();
            on_close_import() => |app| app.close_import();
            on_filter_import() => |app| app.show_import();
            on_pick_option(row) => |app, row: i32| app.pick_option(row as usize);
            on_hear_option(row) => |app, row: i32| app.hear_option(row as usize);
            on_retry_missing() => |app| app.retry_missing();
            on_search(query) => |app, query: slint::SharedString| app.search(&query);
            on_show_side(side) => |app, side: ui::Side| {
                app.settings.side = match side {
                    ui::Side::Playlists => Side::Playlists,
                    ui::Side::Artists => Side::Artists,
                    ui::Side::Albums => Side::Albums,
                };
                app.show_side();
                app.show_side_cards();
                app.save_soon();
            };

            on_new_playlist() => |app| app.ask_dialog(Dialog::New(Vec::new()));
            on_rename_playlist(key) => |app, key: slint::SharedString| {
                if let Some(id) = playlist_id(&key) {
                    app.ask_dialog(Dialog::Rename(id));
                }
            };
            on_delete_playlist(key) => |app, key: slint::SharedString| {
                if let Some(id) = playlist_id(&key) {
                    app.ask_dialog(Dialog::Delete(id));
                }
            };
            on_dialog_done(accepted) => |app, accepted: bool| app.dialog_done(accepted);

            on_play_list(shuffled) => |app, shuffled: bool| {
                let tracks = app.songs.indexes();
                app.play((&app.open_title(), &app.section().to_string()), tracks, (!shuffled).then_some(0), shuffled, false);
            };
            on_play_index(row) => |app, row: i32| {
                let tracks = app.songs.indexes();
                let shuffled = app.settings.shuffled;
                app.play((&app.open_title(), &app.section().to_string()), tracks, Some(row as usize), shuffled, false);
            };
            on_click_song(row, toggle, range) => |app, row: i32, toggle: bool, range: bool| {
                app.songs.click(row as usize, toggle, range);
            };
            on_select_all() => |app| {
                // Not while only the first few are on screen.
                let state = app.state();
                let whole = match state.get_page() {
                    ui::Page::Tracks => true,
                    ui::Page::Search => !state.get_online(),
                    _ => false,
                };
                if whole {
                    app.songs.select_all();
                }
            };
            on_play_card(key) => |app, key: slint::SharedString| app.play_card(&key);
            on_toggle_like(id) => |app, id: i32| app.toggle_like(id as i64);
            on_open_menu(target, x, y) => |app, target: slint::SharedString, x: f32, y: f32| {
                app.open_menu(&target, x, y);
            };
            on_pick_menu(id) => |app, id: slint::SharedString| app.pick_menu(&id);
            on_close_menu() => |app| app.close_menu();

            on_toggle_play() => |app| {
                if app.current.is_some() {
                    app.player.send(Command::TogglePause);
                } else {
                    app.play_card("songs");
                }
            };
            on_next() => |app| app.player.send(Command::Next);
            on_previous() => |app| app.player.send(Command::Previous);
            on_seek(progress) => |app, progress: f32| {
                let length = app.current.as_ref().and_then(|track| track.duration_ms);
                if let Some(length) = length {
                    let target = (length as f64 * progress as f64) as u64;
                    app.state().set_progress(progress);
                    app.player.send(Command::SeekTo(Duration::from_millis(target)));
                }
            };
            on_seek_by(seconds) => |app, seconds: i32| {
                app.player.send(Command::SeekBy(seconds as i64));
            };
            on_set_volume(volume) => |app, volume: f32| app.set_volume((volume * 100.0).round() as u8);
            on_toggle_mute() => |app| {
                if app.settings.volume > 0 {
                    app.volume_before_mute = app.settings.volume;
                    app.set_volume(0);
                } else {
                    app.set_volume(app.volume_before_mute);
                }
            };
            on_toggle_shuffle() => |app| {
                app.settings.shuffled = !app.settings.shuffled;
                app.state().set_shuffled(app.settings.shuffled);
                app.player.send(Command::ToggleShuffle);
                app.save_soon();
            };
            on_cycle_repeat() => |app| {
                app.settings.repeat = match app.settings.repeat {
                    Repeat::Off => Repeat::All,
                    Repeat::All => Repeat::One,
                    Repeat::One => Repeat::Off,
                };
                app.player.send(Command::SetRepeat(app.settings.repeat));
                // The engine sleeps through this one while nothing is queued.
                app.show_repeat();
                app.save_soon();
            };
            on_jump_to(index) => |app, index: i32| app.player.send(Command::JumpTo(index as usize));
            on_dequeue(index) => |app, index: i32| app.player.send(Command::Dequeue(index as usize));
            on_move_in_queue(from, to, queued) => |app, from: i32, to: i32, queued: bool| {
                app.move_in_queue(from as usize, to as usize, queued);
            };
            on_clear_queue() => |app| app.player.send(Command::ClearQueue);

            on_pick_theme(id) => |app, id: slint::SharedString| {
                app.use_theme(&id);
                app.settings.look = app.theme.look;
                if app.theme.from_song {
                    // Without the cover there would be no colours to take.
                    app.settings.background = Background::Song;
                }
                app.show_look();
                app.apply_look(true);
                app.save_soon();
            };
            on_look_changed() => |app| {
                app.read_look();
                app.apply_look(false);
                app.save_soon();
            };
            on_reset_look() => |app| {
                app.settings.look = app.theme.look;
                app.show_look();
                app.apply_look(true);
                app.save_soon();
            };
            on_import_theme() => |app| app.import_theme();
            on_save_theme() => |app| app.save_theme();
            on_open_themes() => |app| {
                let folder = app.themes_folder();
                let opened = std::fs::create_dir_all(&folder)
                    .and_then(|()| std::process::Command::new("explorer").arg(folder).spawn());
                if opened.is_err() {
                    app.toast("Could not open the themes folder");
                }
            };
            on_delete_theme(id) => |app, id: slint::SharedString| app.delete_theme(&id);
            on_pick_background(background) => |app, background: ui::Background| {
                match background {
                    ui::Background::Song => app.set_background(Background::Song),
                    ui::Background::Theme => app.set_background(Background::Theme),
                    ui::Background::Picture => app.pick_picture(),
                }
            };

            on_sound_changed() => |app| app.sound_changed();
            on_move_band(band, decibels) => |app, band: i32, decibels: f32| {
                app.move_band(band as usize, decibels);
            };
            on_pick_preset(name, own) => |app, name: slint::SharedString, own: bool| {
                app.pick_preset(&name, own);
            };
            on_save_preset() => |app| app.ask_preset_name();
            on_delete_preset(name) => |app, name: slint::SharedString| app.delete_preset(&name);
            on_toggle_own_sound() => |app| app.toggle_own_sound();
            on_set_sleep(minutes) => |app, minutes: i32| app.set_sleep(minutes);
            on_discord_changed() => |app| app.discord_changed();

            on_add_folder() => |app| app.add_folder();
            on_rescan() => |app| app.scan(None, false);
            on_setting_changed() => |app| {
                let state = app.state();
                let (visualizer, tray, find_covers) =
                    (state.get_visualizer(), state.get_close_to_tray(), state.get_find_covers());
                let (open, width) = (state.get_sidebar_open(), state.get_sidebar_width());
                let stage_motion = state.get_stage_motion();
                let (lyrics, updates) = (state.get_find_lyrics(), state.get_find_updates());
                let animations = app.ui.global::<ui::Theme>().get_animations();
                app.settings.visualizer = visualizer;
                app.settings.close_to_tray = tray;
                app.settings.stage_motion = stage_motion;
                app.settings.find_lyrics = lyrics;
                app.settings.sync_lyrics = app.state().get_sync_lyrics();
                if updates != app.settings.find_updates {
                    app.settings.find_updates = updates;
                    app.look_for_update();
                }
                if app.settings.find_covers != find_covers {
                    app.settings.find_covers = find_covers;
                    app.covers.worker().allow_online(find_covers);
                    app.reload_covers();
                    app.find_missing_covers();
                }
                app.settings.sidebar_open = open;
                app.settings.sidebar_width = width;
                app.settings.animations = animations;
                app.update_tray();
                app.update_timers();
                app.save_soon();
            };
        }

        // Separate, because these answer.
        state.on_select_none(|| {
            let mut any = false;
            with_app(|app| {
                any = !app.songs.selection().is_empty();
                app.songs.select_none();
            });
            any
        });
        state.on_press_menu(|key| {
            let mut opens_playlists = false;
            with_app(|app| opens_playlists = app.press_menu(&key));
            opens_playlists
        });

        self.ui.window().on_close_requested(|| {
            let mut stay = false;
            with_app(|app| stay = app.settings.close_to_tray && app.tray.is_some());
            if !stay {
                quit();
            }
            CloseRequestResponse::HideWindow
        });
    }

    // ---- Pages ----

    fn open(&mut self, section: &str) {
        if self.history[self.history_at] != section {
            self.history.truncate(self.history_at + 1);
            self.history.push(section.into());
            self.history_at += 1;
        }
        self.show(section);
    }

    fn go(&mut self, by: isize) {
        let Some(at) = self.history_at.checked_add_signed(by) else {
            return;
        };
        if let Some(section) = self.history.get(at).cloned() {
            self.history_at = at;
            self.show(&section);
        }
    }

    fn show(&mut self, section: &str) {
        let page = match section {
            "home" => ui::Page::Home,
            "settings" => ui::Page::Settings,
            "search" => ui::Page::Search,
            "import" => ui::Page::Import,
            _ => ui::Page::Tracks,
        };
        self.songs.select_none();
        self.state().set_list_query("".into());
        self.state().set_list_search_open(false);
        // Coming back to online results, which stay until the next search.
        if section == "search" && self.state().get_query().is_empty() {
            self.state().set_query(self.online.asked.as_str().into());
            self.show_search_hint();
        }
        match page {
            ui::Page::Tracks | ui::Page::Search => self.show_list(section),
            ui::Page::Settings => self.show_folders(),
            ui::Page::Import => self.show_import(),
            ui::Page::Home => {}
        }
        let state = self.state();
        if page != ui::Page::Search {
            state.set_query("".into());
        }
        state.set_page(page);
        state.set_section(section.into());
        state.set_can_go_back(self.history_at > 0);
        state.set_can_go_forward(self.history_at + 1 < self.history.len());
        self.update_timers();
    }

    fn section(&self) -> &str {
        &self.history[self.history_at]
    }

    /// The name of the open list.
    fn open_title(&self) -> String {
        match self.section() {
            "home" => "All songs".into(),
            section => self.title_of(section).0,
        }
    }

    /// A list's name, and that of its icon.
    fn title_of(&self, section: &str) -> (String, &'static str) {
        let tracks = self.catalogue.tracks();
        match section.split_once(':') {
            Some(("artist", name)) => (name.to_string(), "artist"),
            Some(("playlist", _)) => {
                let playlist = playlist_id(section).and_then(|id| self.catalogue.playlist(id));
                (
                    playlist.map(|p| p.name.clone()).unwrap_or_default(),
                    "playlist",
                )
            }
            Some(("album", _)) => {
                let album = self.catalogue.tracks_for(section);
                let album = album.first().and_then(|&i| tracks[i].album.clone());
                (album.unwrap_or_default(), "album")
            }
            _ => match section {
                "liked" => ("Liked Songs".into(), "liked"),
                "recent" => ("Recently played".into(), "recent"),
                "search" => ("Results".into(), "songs"),
                _ => ("All songs".into(), "songs"),
            },
        }
    }

    fn show_list(&mut self, section: &str) {
        let all = if section == "search" {
            self.catalogue.search(&self.state().get_query())
        } else {
            self.catalogue.tracks_for(section)
        };
        let mut indexes = all.clone();
        let query = self.state().get_list_query();
        self.catalogue.narrow(&mut indexes, &query);
        let sort = self.settings.sorts.get(section).copied();
        self.catalogue.sort(&mut indexes, sort.unwrap_or_default());
        let tracks = self.catalogue.tracks();
        let (title, icon) = self.title_of(section);
        self.list_card = matches!(icon, "artist" | "album" | "playlist").then(|| CardItem {
            key: section.into(),
            title: title.clone(),
            subtitle: String::new(),
            seed: seed(section),
            artist: (icon == "artist").then(|| title.clone()),
            songs: all.iter().take(12).copied().collect(),
        });

        let state = self.state();
        state.set_list_title(title.as_str().into());
        state.set_list_subtitle(if query.trim().is_empty() {
            summary(indexes.iter().map(|&i| &tracks[i])).into()
        } else {
            format!("{} of {} songs", indexes.len(), all.len()).into()
        });
        state.set_list_sort(sort_name(sort.unwrap_or_default()).into());
        state.set_list_seed(seed(section));
        state.set_list_icon(self.icon(icon));
        state.set_list_is_playlist(icon == "playlist");
        state.set_list_can_move(
            icon == "playlist" && query.trim().is_empty() && sort.unwrap_or_default() == Sort::Own,
        );
        self.songs.set(tracks.clone(), indexes);
        self.show_list_cover();
    }

    fn show_list_cover(&self) {
        let tracks = self.catalogue.tracks();
        let cover = self.list_card.as_ref().map(|card| {
            // The library may have shrunk since the list was opened.
            let songs = card.songs.iter().filter_map(|&index| tracks.get(index));
            self.covers
                .first(card.artist.as_deref(), songs, Size::Large)
        });
        self.state().set_list_cover(cover.unwrap_or_default());
    }

    fn icon(&self, name: &str) -> Image {
        let icons = self.ui.global::<ui::Icons>();
        match name {
            "artist" => icons.get_artist(),
            "album" => icons.get_album(),
            "liked" => icons.get_liked(),
            "recent" => icons.get_recent(),
            "playlist" => icons.get_playlist(),
            _ => icons.get_songs(),
        }
    }

    fn search(&mut self, query: &str) {
        if query.trim() != self.online.asked {
            self.close_online();
        }
        self.show_search_hint();
        if query.trim().is_empty() {
            if self.section() == "search" {
                self.go(-1);
            }
        } else {
            self.open("search");
        }
    }

    /// Fills everything that depends on which songs exist.
    fn show_library(&mut self) {
        self.show_side_cards();
        let tracks = self.catalogue.tracks();

        let mut quick = vec![
            CardItem {
                key: "liked".into(),
                title: "Liked Songs".into(),
                subtitle: crate::count(self.catalogue.tracks_for("liked").len()),
                seed: 320,
                artist: None,
                songs: Vec::new(),
            },
            CardItem {
                key: "songs".into(),
                title: "All songs".into(),
                subtitle: crate::count(tracks.len()),
                seed: 235,
                artist: None,
                songs: Vec::new(),
            },
        ];
        let artists = self.catalogue.artists().iter().cloned();
        quick.extend(
            self.catalogue
                .playlist_cards()
                .into_iter()
                .chain(artists)
                .take(4),
        );
        let empty = tracks.is_empty();
        self.quick_cards
            .set(tracks, if empty { Vec::new() } else { quick });
        self.album_cards.set(
            tracks,
            self.catalogue.albums().iter().take(12).cloned().collect(),
        );
        self.show_recent_cards();

        self.state().set_empty(empty);
        self.state()
            .set_library_summary(summary(tracks.iter()).into());
        let section = self.section().to_string();
        if !matches!(section.as_str(), "home" | "settings" | "import") {
            self.show_list(&section);
        }
    }

    fn show_side(&self) {
        self.state().set_side(match self.settings.side {
            Side::Playlists => ui::Side::Playlists,
            Side::Artists => ui::Side::Artists,
            Side::Albums => ui::Side::Albums,
        });
    }

    fn show_side_cards(&self) {
        let cards = match self.settings.side {
            Side::Playlists => self.catalogue.playlist_cards(),
            Side::Artists => self.catalogue.artists().to_vec(),
            Side::Albums => self.catalogue.albums().to_vec(),
        };
        self.side_cards.set(self.catalogue.tracks(), cards);

        let playlists = self.catalogue.playlists().iter();
        let names = playlists.map(|playlist| ui::PlaylistName {
            id: playlist.id as i32,
            name: playlist.name.as_str().into(),
        });
        self.state()
            .set_playlists(ModelRc::new(names.collect::<VecModel<_>>()));
    }

    fn show_recent_cards(&self) {
        let tracks = self.catalogue.tracks();
        let cards = self.catalogue.jump_back_in().into_iter().map(|index| {
            let track = &tracks[index];
            CardItem {
                key: format!("track:{}", track.id),
                title: track.title.clone(),
                subtitle: artist_name(track).into(),
                seed: track.id as i32 * 47,
                artist: None,
                songs: vec![index],
            }
        });
        self.recent_cards.set(tracks, cards.collect());
    }

    // ---- Playlists ----

    fn ask_dialog(&mut self, dialog: Dialog) {
        let name = |id| {
            let playlist = self.catalogue.playlist(id);
            playlist
                .map(|playlist| playlist.name.clone())
                .unwrap_or_default()
        };
        let mut note = String::new();
        let mut text = String::new();
        let (title, button) = match &dialog {
            Dialog::New(_) => ("New playlist", "Create"),
            Dialog::Rename(id) => {
                text = name(*id);
                ("Rename playlist", "Rename")
            }
            Dialog::Preset => ("Name this sound", "Save"),
            Dialog::Delete(id) => {
                let name = name(*id);
                note = format!("\"{name}\" will be gone for good. Its songs stay in your library.");
                ("Delete playlist?", "Delete")
            }
        };
        let state = self.state();
        state.set_dialog_title(title.into());
        state.set_dialog_button(button.into());
        state.set_dialog_has_text(note.is_empty());
        state.set_dialog_note(note.into());
        state.set_dialog_text(text.into());
        state.set_dialog_open(true);
        self.dialog = Some(dialog);
    }

    fn dialog_done(&mut self, accepted: bool) {
        self.state().set_dialog_open(false);
        let Some(dialog) = self.dialog.take().filter(|_| accepted) else {
            return;
        };
        let text = self.state().get_dialog_text();
        let name = text.trim();
        let result = match dialog {
            Dialog::New(songs) => {
                let name = if name.is_empty() { "My playlist" } else { name };
                self.library.create_playlist(name).and_then(|id| {
                    songs
                        .iter()
                        .try_for_each(|&song| self.library.add_to_playlist(id, song).map(|_| ()))
                })
            }
            Dialog::Preset => {
                self.save_preset(name);
                return;
            }
            Dialog::Rename(_) if name.is_empty() => return,
            Dialog::Rename(id) => self.library.rename_playlist(id, name),
            Dialog::Delete(id) => {
                let result = self.library.delete_playlist(id);
                self.settings.sound.lists.remove(&format!("playlist:{id}"));
                self.forget_page(&format!("playlist:{id}"));
                result
            }
        };
        self.playlists_changed(result);
    }

    /// Takes a page that no longer exists out of the history.
    fn forget_page(&mut self, section: &str) {
        let here = self
            .history
            .drain(..=self.history_at)
            .filter(|s| s != section);
        let mut kept: Vec<String> = here.collect();
        if kept.is_empty() {
            kept.push("home".into());
        }
        self.history_at = kept.len() - 1;
        kept.extend(self.history.drain(..).filter(|s| s != section));
        self.history = kept;
        let section = self.section().to_string();
        self.show(&section);
    }

    fn add_to_playlist(&mut self, playlist: i64, songs: &[i64]) {
        let mut added = 0;
        let result = songs.iter().try_for_each(|&song| {
            added += usize::from(self.library.add_to_playlist(playlist, song)?);
            Ok(())
        });
        if let Some(playlist) = self.catalogue.playlist(playlist).filter(|_| result.is_ok()) {
            self.toast(&match added {
                0 => format!("Already in {}", playlist.name),
                1 => format!("Added to {}", playlist.name),
                added => format!("{} added to {}", crate::count(added), playlist.name),
            });
        }
        self.playlists_changed(result);
    }

    /// Moves a playlist's song, or all selected ones along with it, to before another row.
    fn move_in_list(&mut self, from: usize, to: usize) {
        let Some(playlist) = playlist_id(self.section()) else {
            return;
        };
        let tracks = self.catalogue.tracks();
        let rows = self.songs.indexes();
        let ids: Vec<i64> = rows.iter().map(|&index| tracks[index].id).collect();
        let Some(&grabbed) = ids.get(from) else {
            return;
        };
        let mut moving = self.songs.selection();
        if !moving.contains(&grabbed) {
            moving = vec![grabbed];
        }
        let stays = |id: &&i64| !moving.contains(id);
        let above = ids.iter().take(to).filter(stays);
        let below = ids.iter().skip(to).filter(stays);
        let order: Vec<i64> = above.chain(&moving).chain(below).copied().collect();
        if order != ids {
            let result = self.library.order_playlist(playlist, &order);
            self.playlists_changed(result);
        }
    }

    fn playlists_changed(&mut self, result: Result<()>) {
        let result = result.and_then(|()| self.catalogue.reload_playlists(&self.library));
        if let Err(error) = result {
            self.toast(&format!("Could not change the playlist: {error:#}"));
        }
        self.show_library();
    }

    // ---- Right-click menu ----

    fn open_menu(&mut self, target: &str, x: f32, y: f32) {
        if target == "sort" {
            self.open_sort_menu(x, y);
            return;
        }
        let tracks = self.catalogue.tracks();
        let row: Option<usize> = target.strip_prefix("row:").and_then(|row| row.parse().ok());
        let queue_index = target.strip_prefix("queue:").and_then(|i| i.parse().ok());
        let song = match (row, queue_index) {
            (Some(row), _) => self.songs.indexes().get(row).map(|&index| tracks[index].id),
            (_, Some(index)) => self.queue.track_at(index).map(|track| track.id),
            _ => target.strip_prefix("track:").and_then(|id| id.parse().ok()),
        };
        let song = song.and_then(|id| self.catalogue.get(id));
        // A right click on one of several selected songs is about all of them.
        let mut several = Vec::new();
        if let (Some(row), Some(song)) = (row, song) {
            let selected = self.songs.selection();
            if !selected.contains(&song.id) {
                self.songs.click(row, false, false);
            } else if selected.len() > 1 {
                several = selected;
            }
        }

        let icons = self.ui.global::<ui::Icons>();
        let entry = |id: &str, text: &str, key: &str, icon: Image| ui::MenuEntry {
            id: id.into(),
            text: text.into(),
            key: key.into(),
            icon,
            divided: false,
            opens_playlists: false,
        };
        let divided = |entry| ui::MenuEntry {
            divided: true,
            ..entry
        };
        let add = ui::MenuEntry {
            opens_playlists: true,
            ..entry("add", "Add to playlist", "A", icons.get_add())
        };
        let queue = entry("queue", "Add to queue", "Q", icons.get_queue());
        let next = entry("next", "Play next", "N", icons.get_next());

        let mut entries = vec![entry("play", "Play", "P", icons.get_play())];
        let songs = if !several.is_empty() {
            entries.extend([queue, next, divided(add)]);
            let liked = |&id: &i64| self.catalogue.get(id).is_some_and(|t| t.liked_at.is_some());
            entries.push(if several.iter().all(liked) {
                entry("like", "Remove from Liked Songs", "L", icons.get_liked())
            } else {
                entry("like", "Add to Liked Songs", "L", icons.get_heart())
            });
            if playlist_id(self.section()).is_some() {
                entries.push(entry(
                    "remove",
                    "Remove from playlist",
                    "X",
                    icons.get_remove(),
                ));
            }
            several
        } else if let Some(song) = song {
            entries.extend([queue, next]);
            if queue_index.is_some() {
                entries.push(entry(
                    "dequeue",
                    "Remove from queue",
                    "X",
                    icons.get_remove(),
                ));
            }
            entries.push(divided(add));
            entries.push(if song.liked_at.is_some() {
                entry("like", "Remove from Liked Songs", "L", icons.get_liked())
            } else {
                entry("like", "Add to Liked Songs", "L", icons.get_heart())
            });
            if row.is_some() && playlist_id(self.section()).is_some() {
                entries.push(entry(
                    "remove",
                    "Remove from playlist",
                    "X",
                    icons.get_remove(),
                ));
            }
            entries.push(divided(entry(
                "artist",
                "Go to artist",
                "R",
                icons.get_artist(),
            )));
            if song.album.is_some() {
                entries.push(entry("album", "Go to album", "B", icons.get_album()));
            }
            entries.push(divided(entry(
                "cover",
                "Choose cover",
                "C",
                icons.get_picture(),
            )));
            vec![song.id]
        } else {
            let songs = self
                .catalogue
                .tracks_for(target)
                .iter()
                .map(|&i| tracks[i].id)
                .collect();
            entries.push(entry("shuffle", "Shuffle", "S", icons.get_shuffle()));
            entries.extend([queue, next, divided(add)]);
            if playlist_id(target).is_some() {
                entries.push(divided(entry("rename", "Rename", "R", icons.get_rename())));
                entries.push(entry("delete", "Delete", "D", icons.get_delete()));
            }
            songs
        };

        let state = self.state();
        state.set_menu(ModelRc::new(VecModel::from(entries.clone())));
        state.set_menu_x(x);
        state.set_menu_y(y);
        state.set_menu_open(true);
        self.menu = Some(Menu {
            target: target.into(),
            row,
            queue_index,
            songs,
            entries,
        });
    }

    fn open_sort_menu(&mut self, x: f32, y: f32) {
        let now = self.settings.sorts.get(self.section()).copied();
        let now = now.unwrap_or_default();
        let icons = self.ui.global::<ui::Icons>();
        let entries: Vec<ui::MenuEntry> = SORTS
            .iter()
            .map(|&(sort, id, key)| ui::MenuEntry {
                id: id.into(),
                text: sort_name(sort).into(),
                key: key.into(),
                icon: if sort == now {
                    icons.get_check()
                } else {
                    Image::default()
                },
                divided: false,
                opens_playlists: false,
            })
            .collect();
        let state = self.state();
        state.set_menu(ModelRc::new(VecModel::from(entries.clone())));
        state.set_menu_x(x);
        state.set_menu_y(y);
        state.set_menu_open(true);
        self.menu = Some(Menu {
            target: "sort".into(),
            row: None,
            queue_index: None,
            songs: Vec::new(),
            entries,
        });
    }

    fn sort_list(&mut self, sort: Sort) {
        let section = self.section().to_string();
        if sort == Sort::Own {
            self.settings.sorts.remove(&section);
        } else {
            self.settings.sorts.insert(section.clone(), sort);
        }
        self.show_list(&section);
        self.save_soon();
    }

    fn close_menu(&mut self) {
        self.state().set_menu_open(false);
        self.menu = None;
    }

    /// Picks the entry with this key. Returns whether it was the one that opens the playlists.
    fn press_menu(&mut self, key: &str) -> bool {
        let entries = self.menu.iter().flat_map(|menu| &menu.entries);
        let pressed = entries
            .filter(|entry| entry.key.to_lowercase() == key.to_lowercase())
            .map(|entry| (entry.id.clone(), entry.opens_playlists))
            .next();
        match pressed {
            Some((_, true)) => true,
            Some((id, false)) => {
                self.pick_menu(&id);
                false
            }
            None => false,
        }
    }

    fn pick_menu(&mut self, id: &str) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        self.state().set_menu_open(false);
        if let Some((sort, ..)) = SORTS.iter().find(|(_, other, _)| *other == id) {
            self.sort_list(*sort);
            return;
        }
        let song = menu.songs.first().copied().unwrap_or_default();
        if let Some(playlist) = playlist_id(id) {
            self.add_to_playlist(playlist, &menu.songs);
            return;
        }
        match id {
            "play" if menu.songs.len() > 1 && menu.row.is_some() => {
                let songs = menu.songs.iter();
                let indexes = songs.filter_map(|&id| self.catalogue.index_of(id));
                let title = self.open_title();
                let list = self.section().to_string();
                self.play((&title, &list), indexes.collect(), Some(0), false, false);
            }
            "like" if menu.songs.len() > 1 => self.like_all(&menu.songs),
            "play" if menu.queue_index.is_some() => {
                let index = menu.queue_index.unwrap_or_default();
                self.player.send(Command::JumpTo(index));
            }
            "dequeue" => {
                if let Some(index) = menu.queue_index {
                    self.player.send(Command::Dequeue(index));
                }
            }
            "play" => match menu.row {
                Some(row) => self.play(
                    (&self.open_title(), &self.section().to_string()),
                    self.songs.indexes(),
                    Some(row),
                    self.settings.shuffled,
                    false,
                ),
                None if menu.target == "songs" => {
                    let all = self.catalogue.tracks_for("songs");
                    self.play(("All songs", "songs"), all, Some(0), false, false);
                }
                None => self.play_card(&menu.target),
            },
            "shuffle" => {
                let indexes = self.catalogue.tracks_for(&menu.target);
                self.play(
                    (&self.title_of(&menu.target).0, &menu.target),
                    indexes,
                    None,
                    true,
                    false,
                );
            }
            "queue" => self.enqueue(&menu.songs, false),
            "next" => self.enqueue(&menu.songs, true),
            "like" => self.toggle_like(song),
            "new-playlist" => self.ask_dialog(Dialog::New(menu.songs)),
            "remove" => {
                if let Some(playlist) = playlist_id(self.section()) {
                    let result = menu
                        .songs
                        .iter()
                        .try_for_each(|&song| self.library.remove_from_playlist(playlist, song));
                    self.playlists_changed(result);
                }
            }
            "artist" => {
                if let Some(key) = self.catalogue.artist_key(song) {
                    self.open(&key);
                }
            }
            "album" => {
                if let Some(key) = self.catalogue.album_key_of(song) {
                    self.open(&key);
                }
            }
            "cover" => self.choose_cover(song),
            "rename" => {
                if let Some(playlist) = playlist_id(&menu.target) {
                    self.ask_dialog(Dialog::Rename(playlist));
                }
            }
            "delete" => {
                if let Some(playlist) = playlist_id(&menu.target) {
                    self.ask_dialog(Dialog::Delete(playlist));
                }
            }
            _ => {}
        }
    }

    // ---- Media keys ----

    fn start_media_controls(&mut self) {
        let controls =
            window::create_control(|| with_app(App::come_forward), quit).and_then(|control| {
                MediaControls::new(control, |request| {
                    send_to_app(move |app| {
                        app.player.send(match request {
                            Request::Play => Command::SetPaused(false),
                            Request::Pause => Command::SetPaused(true),
                            Request::Next => Command::Next,
                            Request::Previous => Command::Previous,
                            Request::SeekTo(position) => Command::SeekTo(position),
                        })
                    })
                })
            });
        self.media = controls.ok();
    }

    /// Tells Windows which song this is.
    fn show_media_song(&self) {
        if let (Some(media), Some(track)) = (&self.media, &self.current) {
            let album = track.album.as_deref().unwrap_or_default();
            let cover = self.covers.worker().file(track);
            media.show_song(&track.title, artist_name(track), album, cover);
        }
    }

    fn show_media_state(&self) {
        if let (Some(media), Some(track)) = (&self.media, &self.current) {
            media.show_state(self.state().get_playing());
            if let Some(length) = track.duration_ms {
                let length = Duration::from_millis(length.max(0) as u64);
                media.show_position(self.player.position(), length);
            }
        }
    }

    fn come_forward(&mut self) {
        let _ = self.ui.show();
        self.ui.window().set_minimized(false);
        window::bring_to_front(self.ui.window());
        self.colour_title_bar();
        self.update_timers();
    }

    // ---- Playing ----

    /// Replaces the queue with a list, given by its name and what it is.
    fn play(
        &mut self,
        (source, list): (&str, &str),
        indexes: Vec<usize>,
        start: Option<usize>,
        shuffled: bool,
        paused: bool,
    ) {
        if indexes.is_empty() {
            return;
        }
        self.source = source.into();
        self.list = list.into();
        self.equalize();
        self.state().set_queue_source(source.into());
        let tracks = self.catalogue.tracks();
        if !paused && self.settings.shuffled != shuffled {
            self.settings.shuffled = shuffled;
            self.save_soon();
        }
        self.player.send(Command::Play {
            tracks: indexes.iter().map(|&index| tracks[index].clone()).collect(),
            start,
            shuffled,
            paused,
        });
    }

    fn play_card(&mut self, key: &str) {
        let id = key.strip_prefix("track:").and_then(|id| id.parse().ok());
        if let Some(index) = id.and_then(|id| self.catalogue.index_of(id)) {
            let shelf = self.catalogue.jump_back_in();
            let start = shelf.iter().position(|&other| other == index);
            self.play(("Jump back in", ""), shelf, start, false, false);
        } else {
            let shuffled = key == "songs";
            self.play(
                (&self.title_of(key).0, key),
                self.catalogue.tracks_for(key),
                (!shuffled).then_some(0),
                shuffled,
                false,
            );
        }
    }

    /// Plays one song of the library, with the rest of it to follow.
    fn play_song(&mut self, id: i64) {
        let all = self.catalogue.tracks_for("songs");
        let index = self.catalogue.index_of(id);
        if let Some(start) = all.iter().position(|&other| Some(other) == index) {
            self.play(
                ("All songs", "songs"),
                all,
                Some(start),
                self.settings.shuffled,
                false,
            );
        }
    }

    /// Queues songs by hand, right after the current one or after others queued that way.
    fn enqueue(&mut self, ids: &[i64], next: bool) {
        let songs: Vec<Track> = ids
            .iter()
            .filter_map(|&id| self.catalogue.get(id).cloned())
            .collect();
        let Some(first) = songs.first() else {
            return;
        };
        if self.current.is_none() {
            let indexes = ids.iter().filter_map(|&id| self.catalogue.index_of(id));
            self.play(("Queue", ""), indexes.collect(), Some(0), false, false);
            return;
        }
        let what = match songs.len() {
            1 => first.title.clone(),
            count => crate::count(count),
        };
        self.toast(&if next {
            format!("Playing next: {what}")
        } else {
            format!("Added to queue: {what}")
        });
        self.player.send(Command::Enqueue {
            tracks: songs,
            next,
        });
    }

    /// Moves a row of the queue into the gap above row `to`, or below the last one.
    fn move_in_queue(&mut self, from: usize, to: usize, queued: bool) {
        let rows = self.queue.indexes();
        let Some(&track) = rows.get(from) else {
            return;
        };
        // The closest row above the gap that stays where it is.
        let above = rows.iter().take(to).rev().find(|&&row| row != track);
        self.player.send(Command::Move {
            track,
            after: above.copied(),
            queued,
        });
    }

    fn toggle_like(&mut self, id: i64) {
        let Some(liked) = self.catalogue.get(id).map(|track| track.liked_at.is_none()) else {
            return;
        };
        if let Err(error) = self.library.set_liked(id, liked) {
            self.toast(&format!("Could not save that: {error}"));
            return;
        }
        self.catalogue.set_liked(id, liked);
        self.songs.update_track(self.catalogue.tracks().clone(), id);
        self.show_current();
        let likes = self.catalogue.tracks_for("liked").len();
        self.quick_cards.set_subtitle("liked", &crate::count(likes));
        if self.section() == "liked" {
            self.show_list("liked");
        }
    }

    /// Likes all of these, or unlikes them if they all are already.
    fn like_all(&mut self, songs: &[i64]) {
        let is_liked = |&id: &i64| self.catalogue.get(id).is_some_and(|t| t.liked_at.is_some());
        let liked = !songs.iter().all(is_liked);
        for &id in songs {
            // Ones that are liked already keep their place.
            if self.catalogue.get(id).is_some_and(|t| t.liked_at.is_some()) == liked {
                continue;
            }
            if let Err(error) = self.library.set_liked(id, liked) {
                self.toast(&format!("Could not save that: {error}"));
                break;
            }
            self.catalogue.set_liked(id, liked);
        }
        self.show_library();
        self.show_current();
    }

    fn set_volume(&mut self, volume: u8) {
        self.settings.volume = volume.min(100);
        self.state().set_volume(self.settings.volume as f32 / 100.0);
        self.player.send(Command::SetVolume(self.settings.volume));
        self.save_soon();
    }

    /// Shows what the player is doing now.
    fn refresh(&mut self) {
        let status = self.player.status();
        for message in &status.messages {
            self.toast(message);
        }

        let current = status.current().cloned();
        let changed = current.as_ref().map(|track| track.id) != self.current.as_ref().map(|t| t.id);
        self.current = current;
        let next = status.upcoming.first().and_then(|&i| status.tracks.get(i));
        self.next_up = next.cloned();
        let state = self.state();
        state.set_playing(matches!(status.state, State::Playing | State::Loading));
        if self.current.is_some() {
            state.set_shuffled(status.shuffled);
        }
        self.show_repeat();
        if let Some(tray) = &self.tray {
            tray.set_playing(state.get_playing());
        }
        if self
            .queue
            .set(status.tracks.clone(), status.upcoming.to_vec())
        {
            state.set_queue_version(state.get_queue_version().wrapping_add(1));
        }
        state.set_queued(status.queued as i32);

        if changed {
            self.counted = false;
            self.show_current();
            self.show_cover();
            self.dress_stage();
            self.show_media_song();
            self.paint(true);
            self.settings.last_track = self.current.as_ref().map(|track| track.id);
            self.save_soon();
        }
        self.show_position();
        self.follow_lyrics();
        self.show_media_state();
        self.check_sleep(status.state);
        self.tell_discord();
        self.update_timers();
    }

    fn show_repeat(&self) {
        self.state().set_repeat(match self.settings.repeat {
            Repeat::Off => ui::RepeatMode::Off,
            Repeat::All => ui::RepeatMode::All,
            Repeat::One => ui::RepeatMode::One,
        });
    }

    fn show_current(&self) {
        let state = self.state();
        state.set_has_track(self.current.is_some());
        state.set_current(match &self.current {
            Some(track) => ui::Current {
                id: track.id as i32,
                title: track.title.as_str().into(),
                artist: artist_name(track).into(),
                album: track.album.as_deref().unwrap_or_default().into(),
                liked: self
                    .catalogue
                    .get(track.id)
                    .is_some_and(|t| t.liked_at.is_some()),
            },
            None => ui::Current {
                id: -1,
                ..Default::default()
            },
        });
        let length = self.current.as_ref().and_then(|track| track.duration_ms);
        state.set_length(length.map_or("-:--".into(), |ms| clock(ms).into()));
    }

    fn show_cover(&self) {
        let cover = self
            .current
            .as_ref()
            .map(|track| self.covers.get(track, Size::Large));
        self.state().set_cover(cover.unwrap_or_default());
    }

    fn show_position(&mut self) {
        let Some(track) = &self.current else {
            return;
        };
        let position = self.player.position();
        let ms = position.as_millis() as i64;
        if !self.counted && position >= PLAYED_AFTER {
            self.counted = true;
            let id = track.id;
            if self.library.mark_played(id).is_ok() {
                self.catalogue.mark_played(id);
                // Not while the page is open, so cards don't move under the mouse.
                if self.section() != "home" {
                    self.show_recent_cards();
                }
            }
        }
        if self.ui.window().is_minimized() {
            return;
        }
        let state = self.state();
        state.set_position(clock(ms).into());
        let length = self.current.as_ref().and_then(|track| track.duration_ms);
        state.set_progress(length.map_or(0.0, |length| ms as f32 / length.max(1) as f32));
    }

    /// Timers only run while there is something to update, so an idle app uses no CPU.
    fn update_timers(&mut self) {
        let playing = self.state().get_playing();
        run_while(playing, &self.progress_timer, 250, |app| {
            app.show_position();
            app.update_timers();
        });

        let visible = self.ui.window().is_visible() && !self.ui.window().is_minimized();
        if self.was_visible && !visible {
            self.tidy_soon();
        }
        self.was_visible = visible;
        let dancing = playing || !self.visualizer.is_still();
        let ring = self.settings.visualizer && self.settings.animations;
        let ring = ring && visible && dancing && self.section() == "home";
        let ring = ring && !self.stage_is_open();
        run_while(ring, &self.visualizer_timer, 33, |app| {
            let playing = app.state().get_playing();
            let samples = playing.then(|| app.player.tap().read());
            app.visualizer.update(samples, 0.033, true);
            if !playing {
                app.update_timers();
            }
        });

        self.update_stage_timers(visible, playing);

        let slow = self.section() == "settings" || self.theme_changed.is_some();
        run_while(slow && visible, &self.slow_timer, 1000, |app| {
            if app.section() == "settings" {
                app.show_memory();
            }
            app.reload_theme();
        });
        if self.section() == "settings" {
            self.show_memory();
        }
    }

    /// Once per start, a little later so it doesn't slow that down.
    fn look_for_update(&self) {
        if !self.settings.find_updates {
            self.state().set_update_version("".into());
            return;
        }
        std::thread::spawn(|| {
            std::thread::sleep(CALM * 2);
            if let Ok(Some(release)) = update::newer() {
                send_to_app(move |app| {
                    let state = app.state();
                    state.set_update_version(release.version.into());
                    state.set_update_page(release.page.into());
                });
            }
        });
    }

    fn show_memory(&self) {
        let used = memory::used().map_or("unknown".into(), |b| {
            format!("{:.0} MB", b as f64 / 1048576.0)
        });
        self.state().set_memory(used.into());
    }

    // ---- Covers and backgrounds ----

    fn cover_done(&mut self, done: Done) {
        match done {
            Done::Cover(key, size, picture) => {
                self.covers.arrived(key.clone(), size, picture);
                self.show_covers_of(&key);
            }
            Done::Found(keys) => {
                for key in keys {
                    self.covers.forget_one(&key);
                    self.show_covers_of(&key);
                    self.redress_stage(&key);
                    if let Key::Song(id) = key {
                        self.cover_link_outdated(id);
                    }
                    let current = self.current.as_ref().map(|track| Key::Song(track.id));
                    if current == Some(key) {
                        self.show_media_song();
                        self.paint(true);
                    }
                }
            }
            Done::Backdrop(backdrop) => self.show_backdrop(backdrop),
            Done::Stage(song, art) => self.stage_arrived(song, *art),
        }
    }

    /// Redraws everything that shows this cover.
    fn show_covers_of(&self, key: &Key) {
        self.songs.cover_arrived(key);
        self.queue.cover_arrived(key);
        for cards in self.card_models() {
            cards.cover_arrived(key);
        }
        if self
            .current
            .as_ref()
            .is_some_and(|track| Key::Song(track.id) == *key)
        {
            self.show_cover();
        }
        self.show_list_cover();
    }

    fn card_models(&self) -> [&Rc<CardModel>; 4] {
        [
            &self.side_cards,
            &self.quick_cards,
            &self.recent_cards,
            &self.album_cards,
        ]
    }

    /// Loads every visible cover again.
    fn reload_covers(&self) {
        self.covers.forget();
        self.songs.covers_changed();
        self.queue.covers_changed();
        for cards in self.card_models() {
            cards.covers_changed();
        }
        self.show_cover();
        self.show_list_cover();
    }

    fn choose_cover(&mut self, id: i64) {
        let Some(track) = self.catalogue.get(id).cloned() else {
            return;
        };
        let folder = self.covers.worker().folder().to_path_buf();
        let dialog = rfd::FileDialog::new()
            .set_title("Choose a cover")
            .add_filter("Pictures", &["jpg", "jpeg", "png", "webp"]);
        let pick = move || {
            let picture = dialog.pick_file()?;
            Some(covers::choose(&folder, &track, &picture))
        };
        ask(pick, move |app, result| match result {
            Ok(()) => app.cover_done(Done::Found(vec![Key::Song(id)])),
            Err(error) => app.toast(&format!("Could not use that: {error:#}")),
        });
    }

    fn show_backdrop(&mut self, backdrop: Backdrop) {
        let picture = Image::from_rgb8(backdrop.picture);
        let state = self.state();
        let shows_b = state.get_backdrop_shows_b();
        // Fading puts it on the hidden layer first, a slider changes the visible one directly.
        if shows_b == self.fade_backdrop {
            state.set_backdrop_a(picture);
        } else {
            state.set_backdrop_b(picture);
        }
        if self.fade_backdrop {
            state.set_backdrop_shows_b(!shows_b);
            self.fade_backdrop = false;
            self.backdrop_timer
                .start(TimerMode::SingleShot, FADED_OUT, || {
                    with_app(App::drop_old_backdrop)
                });
        }
        self.song_accent = backdrop.accent;
        self.title_bar = backdrop.top;
        self.surroundings = backdrop.average;
        self.show_panels();
        self.show_accent();
        self.colour_title_bar();
    }

    fn drop_old_backdrop(&mut self) {
        let state = self.state();
        if state.get_backdrop_shows_b() {
            state.set_backdrop_a(Image::default());
        } else {
            state.set_backdrop_b(Image::default());
        }
    }

    /// Gives unused RAM back once things have calmed down.
    fn tidy_soon(&self) {
        self.tidy_timer.start(TimerMode::SingleShot, CALM, || {
            with_app(|app| {
                app.library.tidy();
                memory::tidy();
            })
        });
    }

    fn paint(&mut self, fade: bool) {
        self.fade_backdrop |= fade;
        let current = || self.current.clone().map(Box::new);
        let source = match self.settings.background {
            Background::Song => current().map_or(Source::None, Source::Cover),
            Background::Theme => Source::None,
            Background::Picture => self
                .settings
                .picture
                .clone()
                .map_or(Source::None, Source::Picture),
        };
        let accent_from = self.settings.look.song_accent.then(current).flatten();
        self.covers.worker().paint(BackdropJob {
            theme: self.theme.clone(),
            look: self.settings.look,
            source,
            accent_from,
        });
    }

    fn colour_title_bar(&self) {
        // The cover screen has its own colours.
        if !self.stage_is_open() {
            window::colour_title_bar(self.ui.window(), self.title_bar, self.theme.text);
        }
    }

    fn set_background(&mut self, background: Background) {
        self.settings.background = background;
        self.state().set_background(match background {
            Background::Song => ui::Background::Song,
            Background::Theme => ui::Background::Theme,
            Background::Picture => ui::Background::Picture,
        });
        self.paint(true);
        self.save_soon();
    }

    fn pick_picture(&mut self) {
        let dialog = rfd::FileDialog::new()
            .set_title("Pick a background")
            .add_filter("Pictures", &["jpg", "jpeg", "png", "webp"]);
        ask(
            move || dialog.pick_file(),
            |app, path| {
                app.settings.picture = Some(path);
                app.set_background(Background::Picture);
            },
        );
    }

    // ---- Themes ----

    fn themes_folder(&self) -> PathBuf {
        self.data.join("themes")
    }

    fn load_themes(&mut self) {
        let built_in = theme::built_in()
            .into_iter()
            .map(|(id, theme)| (id, theme, false));
        let installed = theme::installed(&self.themes_folder());
        let installed = installed.into_iter().map(|(id, theme)| (id, theme, true));
        self.themes = built_in.chain(installed).collect();
        let cards = self.themes.iter().map(|(id, theme, custom)| ui::ThemeCard {
            id: id.as_str().into(),
            name: theme.name.as_str().into(),
            author: theme.author.as_str().into(),
            first: theme.gradient(0.0).to_slint(),
            second: theme.gradient(0.5).to_slint(),
            third: theme.gradient(1.0).to_slint(),
            accent: theme.accent.to_slint(),
            panel: theme.panel.to_slint(),
            text: theme.text.to_slint(),
            custom: *custom,
        });
        self.state()
            .set_themes(ModelRc::new(cards.collect::<VecModel<_>>()));
    }

    /// Falls back to the default when the theme is gone.
    fn use_theme(&mut self, id: &str) {
        let found = self.themes.iter().find(|(other, ..)| other == id);
        let Some((id, theme, custom)) = found.or(self.themes.first()).cloned() else {
            return;
        };
        let file = self.themes_folder().join(&id);
        self.theme_changed = custom.then(|| modified(&file)).flatten();
        self.state().set_theme(id.as_str().into());
        self.settings.theme = id;
        self.theme = theme;
        self.update_timers();
    }

    /// Picks up edits to the theme file while the app is running.
    fn reload_theme(&mut self) {
        let Some(before) = self.theme_changed else {
            return;
        };
        let file = self.themes_folder().join(&self.settings.theme);
        let Some(now) = modified(&file).filter(|&now| now != before) else {
            return;
        };
        self.theme_changed = Some(now);
        match theme::load(&file) {
            Ok(theme) => {
                self.settings.look = theme.look;
                self.theme = theme;
                self.load_themes();
                self.show_look();
                self.apply_look(true);
                self.save_soon();
            }
            Err(error) => self.toast(&format!("Theme not reloaded: {error:#}")),
        }
    }

    /// Puts the saved look on the sliders.
    fn show_look(&self) {
        let look = &self.settings.look;
        let state = self.state();
        state.set_transparency(look.transparency);
        state.set_glass_blur(look.glass_blur);
        state.set_backdrop_blur(look.background_blur);
        state.set_brightness(look.brightness);
        state.set_contrast(look.contrast);
        state.set_saturation(look.saturation);
        state.set_rounding(look.rounding);
        state.set_song_colours(look.strength);
        state.set_song_accent(look.song_accent);
        state.set_background(match self.settings.background {
            Background::Song => ui::Background::Song,
            Background::Theme => ui::Background::Theme,
            Background::Picture => ui::Background::Picture,
        });
    }

    fn read_look(&mut self) {
        let state = self.state();
        let look = Look {
            transparency: state.get_transparency(),
            glass_blur: state.get_glass_blur(),
            background_blur: state.get_backdrop_blur(),
            brightness: state.get_brightness(),
            contrast: state.get_contrast(),
            saturation: state.get_saturation(),
            rounding: state.get_rounding(),
            strength: state.get_song_colours(),
            song_accent: state.get_song_accent(),
        };
        self.settings.look = look;
    }

    fn apply_look(&mut self, fade: bool) {
        let look = &self.settings.look;
        let colours = self.ui.global::<ui::Theme>();
        colours.set_text(self.theme.text.to_slint());
        self.show_panels();
        colours.set_dark(self.theme.text.luminance() > 0.5);
        colours.set_panel_opacity(0.05 + 0.9 * (1.0 - look.transparency));
        colours.set_glass_blur(look.glass_blur * 56.0);
        colours.set_radius(look.rounding * 32.0);
        self.show_accent();
        self.paint(fade);
    }

    fn show_panels(&self) {
        let (panel, base) = if self.theme.from_song && self.surroundings != Rgb::default() {
            // Smoked glass in the cover's own tone, dark enough for white text.
            let dark = self.surroundings.mix(Rgb([0; 3]), 0.72);
            (dark, self.surroundings.mix(dark, 0.6))
        } else {
            let middle = self.theme.gradient(0.5);
            (self.theme.panel, middle.mix(self.theme.panel, 0.5))
        };
        let colours = self.ui.global::<ui::Theme>();
        colours.set_panel(panel.to_slint());
        colours.set_base(base.to_slint());
    }

    fn show_accent(&self) {
        let song = self.song_accent.filter(|_| self.settings.look.song_accent);
        let accent = song.unwrap_or(self.theme.accent);
        let colours = self.ui.global::<ui::Theme>();
        colours.set_accent(accent.to_slint());
        colours.set_on_accent(accent.readable_on_top().to_slint());
    }

    fn import_theme(&mut self) {
        let dialog = rfd::FileDialog::new()
            .set_title("Import a theme")
            .add_filter("Themes", &["toml", "ini"]);
        ask(
            move || dialog.pick_file(),
            |app, path| {
                let imported = theme::load(&path)
                    .and_then(|theme| theme::install(&app.themes_folder(), &theme));
                match imported {
                    Ok(id) => app.switch_to_installed(&id, "Theme imported"),
                    Err(error) => app.toast(&format!("Could not import that: {error:#}")),
                }
            },
        );
    }

    fn save_theme(&mut self) {
        let theme = Theme {
            name: format!("My {}", self.theme.name.trim_start_matches("My ")),
            look: self.settings.look,
            ..self.theme.clone()
        };
        match theme::install(&self.themes_folder(), &theme) {
            Ok(id) => self.switch_to_installed(&id, "Saved as a new theme"),
            Err(error) => self.toast(&format!("Could not save the theme: {error:#}")),
        }
    }

    fn switch_to_installed(&mut self, id: &str, message: &str) {
        self.load_themes();
        self.use_theme(id);
        self.settings.look = self.theme.look;
        self.show_look();
        self.apply_look(true);
        self.save_soon();
        self.toast(message);
    }

    fn delete_theme(&mut self, id: &str) {
        // Only ever a file listed from the folder itself.
        if !self
            .themes
            .iter()
            .any(|(other, _, custom)| *custom && other == id)
        {
            return;
        }
        match std::fs::remove_file(self.themes_folder().join(id)) {
            Ok(()) => self.load_themes(),
            Err(error) => self.toast(&format!("Could not delete the theme: {error}")),
        }
    }

    // ---- Library ----

    fn show_folders(&self) {
        let drives = volume::online();
        let roots = self.library.roots().unwrap_or_default();
        let folders = roots.iter().map(|(serial, path)| match drives.get(serial) {
            Some(mount) => volume::display(&mount.join(path)).into(),
            None => slint::format!("{path} (drive not connected)"),
        });
        self.state()
            .set_folders(ModelRc::new(folders.collect::<VecModel<_>>()));
    }

    fn add_folder(&mut self) {
        let dialog = rfd::FileDialog::new().set_title("Pick your music folder");
        ask(
            move || dialog.pick_folder(),
            |app, folder| app.scan(Some(folder), false),
        );
    }

    /// Scans one folder, or all known ones, without holding up the interface.
    fn scan(&mut self, folder: Option<PathBuf>, quiet: bool) {
        if self.state().get_scanning() {
            return;
        }
        self.state().set_scanning(true);
        let database = self.data.join("library.db");
        std::thread::spawn(move || {
            let result = scan_folders(&database, folder);
            send_to_app(move |app| app.scanned(result, quiet));
        });
    }

    /// Fills in covers for the whole library, a song at a time.
    fn find_missing_covers(&self) {
        if self.settings.find_covers {
            let tracks = self.catalogue.tracks().iter().rev().cloned().collect();
            self.covers.worker().find_missing(tracks);
        }
    }

    fn scanned(&mut self, result: Result<scanner::Report>, quiet: bool) {
        self.state().set_scanning(false);
        self.find_missing_covers();
        let report = match result {
            Ok(report) => report,
            Err(error) => {
                if !quiet {
                    self.toast(&format!("Scan failed: {error:#}"));
                }
                return;
            }
        };
        let changed = report.added + report.updated + report.missing;
        if changed > 0 {
            if report.updated > 0 {
                self.covers.forget();
            }
            self.reload_library();
            self.show_online_marks();
        }
        self.show_folders();
        if !quiet || report.added > 0 {
            self.toast(&match (report.added, report.missing) {
                (0, 0) => "Your library is up to date".to_string(),
                (added, 0) => format!("{} added", crate::count(added)),
                (0, missing) => format!("{} gone", crate::count(missing)),
                (added, missing) => format!("{} added, {missing} gone", crate::count(added)),
            });
        }
    }

    /// Picks up songs that were added, changed or removed.
    fn reload_library(&mut self) {
        self.tidy_soon();
        match Catalogue::load(&self.library) {
            Ok(catalogue) => self.catalogue = catalogue,
            Err(error) => self.toast(&format!("Could not read the library: {error:#}")),
        }
        self.show_library();
        self.show_current();
        self.measure_library();
    }

    // ---- The rest ----

    fn update_tray(&mut self) {
        if !self.settings.close_to_tray {
            self.tray = None;
            return;
        }
        if self.tray.is_some() {
            return;
        }
        let tray = ui::Tray::new().and_then(|tray| {
            tray.on_open(|| with_app(App::come_forward));
            tray.on_toggle_play(|| with_app(|app| app.player.send(Command::TogglePause)));
            tray.on_next(|| with_app(|app| app.player.send(Command::Next)));
            tray.on_quit(|| {
                quit();
            });
            tray.show()?;
            Ok(tray)
        });
        match tray {
            Ok(tray) => self.tray = Some(tray),
            Err(error) => self.toast(&format!("No tray icon: {error}")),
        }
    }

    fn toast(&self, message: &str) {
        self.state().set_toast(message.into());
        self.toast_timer
            .start(TimerMode::SingleShot, TOAST_TIME, || {
                with_app(|app| app.state().set_toast("".into()))
            });
    }

    /// Waits for a quiet moment, so dragging a slider doesn't write the file over and over.
    fn save_soon(&self) {
        self.save_timer
            .start(TimerMode::SingleShot, Duration::from_millis(800), || {
                with_app(|app| app.save())
            });
    }

    fn save(&self) {
        if let Err(error) = self.settings.save(&self.data.join("settings.toml")) {
            self.toast(&format!("Could not save your settings: {error:#}"));
        }
        let downloads = self.data.join("downloads.json");
        let _ = match self.online.unfinished() {
            none if none.is_empty() => std::fs::remove_file(downloads),
            left => std::fs::write(downloads, serde_json::to_string(&left).unwrap_or_default()),
        };
        self.save_import();
    }
}

/// Each order with its menu entry's ID and key.
const SORTS: [(Sort, &str, &str); 5] = [
    (Sort::Own, "sort:own", "O"),
    (Sort::Title, "sort:title", "T"),
    (Sort::Artist, "sort:artist", "A"),
    (Sort::Newest, "sort:newest", "N"),
    (Sort::Length, "sort:length", "L"),
];

fn sort_name(sort: Sort) -> &'static str {
    match sort {
        Sort::Own => "Original order",
        Sort::Title => "Title",
        Sort::Artist => "Artist",
        Sort::Newest => "Newest first",
        Sort::Length => "Length",
    }
}

fn run_while(wanted: bool, timer: &Timer, every_ms: u64, action: fn(&mut App)) {
    if wanted && !timer.running() {
        let every = Duration::from_millis(every_ms);
        timer.start(TimerMode::Repeated, every, move || with_app(action));
    } else if !wanted && timer.running() {
        timer.stop();
    }
}

/// Shows a file dialog on its own thread, so the interface keeps running behind it.
fn ask<T: Send + 'static>(
    dialog: impl FnOnce() -> Option<T> + Send + 'static,
    then: impl FnOnce(&mut App, T) + Send + 'static,
) {
    std::thread::spawn(move || {
        if let Some(answer) = dialog() {
            send_to_app(move |app| then(app, answer));
        }
    });
}

fn scan_folders(database: &std::path::Path, folder: Option<PathBuf>) -> Result<scanner::Report> {
    let mut library = Library::open(database)?;
    let folders = match folder {
        Some(folder) => vec![folder],
        None => {
            let drives = volume::online();
            let roots = library.roots()?.into_iter();
            roots
                .filter_map(|(serial, path)| Some(drives.get(&serial)?.join(path)))
                .collect()
        }
    };
    let mut total = scanner::Report::default();
    for folder in folders {
        let report = scanner::scan(&mut library, &folder, |_| ())?;
        total.added += report.added;
        total.updated += report.updated;
        total.missing += report.missing;
    }
    Ok(total)
}

fn modified(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

fn greeting(hour: u16) -> &'static str {
    match hour {
        5..=11 => "Good morning",
        12..=17 => "Good afternoon",
        _ => "Good evening",
    }
}

fn playlist_id(key: &str) -> Option<i64> {
    key.strip_prefix("playlist:")?.parse().ok()
}

/// A steady colour for things without a cover.
fn seed(text: &str) -> i32 {
    text.bytes()
        .fold(7, |sum: i32, b| (sum * 31 + b as i32) % 36_000)
}
