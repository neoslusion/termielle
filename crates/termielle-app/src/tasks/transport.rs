use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Sessions,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Playback,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Toggle,
    Previous,
    Next,
    /// Turns shuffle on or off.
    Shuffle,
    /// Steps repeat: off, all, one.
    Repeat,
    /// Jumps to this many milliseconds into the track.
    Seek(u64),
}

#[derive(Clone, Debug)]
pub struct Request {
    pub app: String,
    pub command: Command,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("The displayed player is no longer available. Open the player and try again.")]
    MissingSession,
    #[error("This player does not support that media command for the current clip.")]
    Unsupported,
    #[error("The player did not accept the media command. Try controlling it in the player.")]
    Rejected,
    #[error("Windows could not control the player: {0}")]
    Windows(#[from] windows::core::Error),
}

#[derive(Default)]
struct Capabilities {
    play: bool,
    pause: bool,
    toggle: bool,
    previous: bool,
    next: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Play,
    Pause,
    Toggle,
    Previous,
    Next,
}

fn operation(command: Command, playing: bool, controls: &Capabilities) -> Option<Operation> {
    match command {
        Command::Toggle if playing && controls.pause => Some(Operation::Pause),
        Command::Toggle if !playing && controls.play => Some(Operation::Play),
        Command::Toggle if controls.toggle => Some(Operation::Toggle),
        Command::Previous if controls.previous => Some(Operation::Previous),
        Command::Next if controls.next => Some(Operation::Next),
        _ => None,
    }
}

fn find_session(app: &str) -> Result<Session, Error> {
    if app.trim().is_empty() {
        return Err(Error::MissingSession);
    }
    let manager = super::block_async(
        Sessions::RequestAsync()?,
        |op| op.Status(),
        |op| op.GetResults(),
    )?;
    if let Ok(current) = manager.GetCurrentSession() {
        if current.SourceAppUserModelId()? == app {
            return Ok(current);
        }
    }
    let sessions = manager.GetSessions()?;
    let mut matching = None;
    for index in 0..sessions.Size()? {
        let session = sessions.GetAt(index)?;
        if session.SourceAppUserModelId()? == app {
            if matching.is_some() {
                return Err(Error::MissingSession);
            }
            matching = Some(session);
        }
    }
    matching.ok_or(Error::MissingSession)
}

pub fn execute(request: &Request) -> Result<(), Error> {
    let _apartment =
        crate::apartment::Apartment::new(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED)?;
    let session = find_session(&request.app)?;
    let playback = session.GetPlaybackInfo()?;
    let controls = playback.Controls()?;
    let pending = match request.command {
        Command::Shuffle => {
            if !controls.IsShuffleEnabled()? {
                return Err(Error::Unsupported);
            }
            let on = playback
                .IsShuffleActive()
                .and_then(|r| r.Value())
                .unwrap_or(false);
            Some(session.TryChangeShuffleActiveAsync(!on)?)
        }
        Command::Repeat => {
            use windows::Media::MediaPlaybackAutoRepeatMode as Mode;
            if !controls.IsRepeatEnabled()? {
                return Err(Error::Unsupported);
            }
            let next = match playback.AutoRepeatMode().and_then(|r| r.Value()) {
                Ok(Mode::List) => Mode::Track,
                Ok(Mode::Track) => Mode::None,
                _ => Mode::List,
            };
            Some(session.TryChangeAutoRepeatModeAsync(next)?)
        }
        Command::Seek(ms) => {
            if !controls.IsPlaybackPositionEnabled()? {
                return Err(Error::Unsupported);
            }
            let start = session.GetTimelineProperties()?.StartTime()?.Duration;
            Some(session.TryChangePlaybackPositionAsync(start + (ms as i64) * 10_000)?)
        }
        _ => None,
    };
    if let Some(pending) = pending {
        return accepted(super::block_async(
            pending,
            |op| op.Status(),
            |op| op.GetResults(),
        )?);
    }
    let capabilities = Capabilities {
        play: controls.IsPlayEnabled()?,
        pause: controls.IsPauseEnabled()?,
        toggle: controls.IsPlayPauseToggleEnabled()?,
        previous: controls.IsPreviousEnabled()?,
        next: controls.IsNextEnabled()?,
    };
    let operation = operation(
        request.command,
        playback.PlaybackStatus()? == Playback::Playing,
        &capabilities,
    )
    .ok_or(Error::Unsupported)?;
    let pending = match operation {
        Operation::Play => session.TryPlayAsync()?,
        Operation::Pause => session.TryPauseAsync()?,
        Operation::Toggle => session.TryTogglePlayPauseAsync()?,
        Operation::Previous => session.TrySkipPreviousAsync()?,
        Operation::Next => session.TrySkipNextAsync()?,
    };
    accepted(super::block_async(
        pending,
        |op| op.Status(),
        |op| op.GetResults(),
    )?)
}

fn accepted(success: bool) -> Result<(), Error> {
    if success {
        Ok(())
    } else {
        Err(Error::Rejected)
    }
}
