//! Windows' media controls: the play and skip keys on keyboards and headsets, and the song in
//! the volume panel. Windows sends the key presses here, so no keyboard is being watched.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use windows::core::{factory, HSTRING};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
    SystemMediaTransportControls, SystemMediaTransportControlsButton as Button,
    SystemMediaTransportControlsButtonPressedEventArgs,
    SystemMediaTransportControlsTimelineProperties,
};
use windows::Storage::Streams::{
    DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;

pub enum Request {
    Play,
    Pause,
    Next,
    Previous,
    SeekTo(Duration),
}

pub struct MediaControls {
    controls: SystemMediaTransportControls,
}

impl MediaControls {
    /// `on_request` runs on one of Windows' own threads.
    pub fn new(
        window: HWND,
        on_request: impl Fn(Request) + Clone + Send + Sync + 'static,
    ) -> Result<Self> {
        let interop =
            factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
        let controls: SystemMediaTransportControls = unsafe { interop.GetForWindow(window)? };
        controls.SetIsPlayEnabled(true)?;
        controls.SetIsPauseEnabled(true)?;
        controls.SetIsNextEnabled(true)?;
        controls.SetIsPreviousEnabled(true)?;

        let on_button = on_request.clone();
        controls.ButtonPressed(
            &TypedEventHandler::new(
                move |_,
                      event: windows::core::Ref<
                    SystemMediaTransportControlsButtonPressedEventArgs,
                >| {
                    match event.ok()?.Button()? {
                        Button::Play => on_button(Request::Play),
                        Button::Pause | Button::Stop => on_button(Request::Pause),
                        Button::Next => on_button(Request::Next),
                        Button::Previous => on_button(Request::Previous),
                        _ => {}
                    }
                    Ok(())
                },
            ),
        )?;
        // Older versions of Windows 10 can't seek from there.
        let _ = controls.PlaybackPositionChangeRequested(&TypedEventHandler::new(
            move |_, event: windows::core::Ref<PlaybackPositionChangeRequestedEventArgs>| {
                let position = event.ok()?.RequestedPlaybackPosition()?;
                on_request(Request::SeekTo(Duration::from(position)));
                Ok(())
            },
        ));
        Ok(Self { controls })
    }

    /// Shows a song, with the cover from a file on disk.
    pub fn show_song(&self, title: &str, artist: &str, album: &str, cover: Option<PathBuf>) {
        let controls = self.controls.clone();
        let [title, artist, album] = [title, artist, album].map(HSTRING::from);
        // Reading the cover can take a moment, so not on the interface's thread.
        std::thread::spawn(move || -> Result<()> {
            let updater = controls.DisplayUpdater()?;
            updater.SetType(MediaPlaybackType::Music)?;
            let music = updater.MusicProperties()?;
            music.SetTitle(&title)?;
            music.SetArtist(&artist)?;
            music.SetAlbumTitle(&album)?;
            match cover.and_then(|file| std::fs::read(file).ok()) {
                Some(bytes) => updater.SetThumbnail(&picture(&bytes)?)?,
                None => updater.SetThumbnail(None)?,
            }
            Ok(updater.Update()?)
        });
    }

    pub fn show_state(&self, playing: bool) {
        let state = if playing {
            MediaPlaybackStatus::Playing
        } else {
            MediaPlaybackStatus::Paused
        };
        let _ = self.controls.SetIsEnabled(true);
        let _ = self.controls.SetPlaybackStatus(state);
    }

    pub fn show_position(&self, position: Duration, length: Duration) {
        let update = || -> windows::core::Result<()> {
            let timeline = SystemMediaTransportControlsTimelineProperties::new()?;
            timeline.SetStartTime(TimeSpan::default())?;
            timeline.SetMinSeekTime(TimeSpan::default())?;
            timeline.SetPosition(TimeSpan::from(position.min(length)))?;
            timeline.SetMaxSeekTime(TimeSpan::from(length))?;
            timeline.SetEndTime(TimeSpan::from(length))?;
            self.controls.UpdateTimelineProperties(&timeline)
        };
        let _ = update();
    }
}

impl Drop for MediaControls {
    fn drop(&mut self) {
        let _ = self.controls.SetIsEnabled(false);
    }
}

fn picture(bytes: &[u8]) -> windows::core::Result<RandomAccessStreamReference> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.DetachStream()?;
    stream.Seek(0)?;
    RandomAccessStreamReference::CreateFromStream(&stream)
}
