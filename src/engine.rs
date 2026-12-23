//! Playback: owns the queue and the librespot player and records what was heard.

use crate::backend::{Emit, Evt, Tone};
use crate::config::{Paths, Settings};
use crate::model::Track;
use crate::queue::{Queue, Repeat};
use crate::store::{Play, Store};
use anyhow::{Result, anyhow, bail};
use librespot_core::{Session, SessionConfig, SpotifyUri, authentication::Credentials, cache::Cache};
use librespot_playback::{
    audio_backend,
    config::{AudioFormat, Bitrate, PlayerConfig},
    mixer::{self, Mixer, MixerConfig},
    player::{Player, PlayerEvent},
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

pub enum Control {
    Play {
        tracks: Vec<Arc<Track>>,
        start: Option<usize>,
    },
    Enqueue(Vec<Arc<Track>>),
    Jump(usize),
    Unqueue(usize),
    Toggle,
    Next,
    Previous,
    Seek(u32),
    Volume(f32),
    Shuffle(bool),
    Repeat(Repeat),
    /// Access token from the browser login.
    Login(String),
    Logout,
    Settings(Settings),
    ReopenAudio,
    Quit(oneshot::Sender<()>),
}

/// Snapshot for the user interface.
#[derive(Clone)]
pub struct Playback {
    pub track: Option<Arc<Track>>,
    pub playing: bool,
    pub loading: bool,
    position_ms: u32,
    at: Instant,
    pub volume: f32,
    pub shuffle: bool,
    pub repeat: Repeat,
    /// The first `manual` entries of `upcoming` were queued by hand.
    pub manual: usize,
    pub upcoming: Vec<Arc<Track>>,
}

impl Default for Playback {
    fn default() -> Self {
        Playback {
            track: None,
            playing: false,
            loading: false,
            position_ms: 0,
            at: Instant::now(),
            volume: 0.7,
            shuffle: false,
            repeat: Repeat::Off,
            manual: 0,
            upcoming: Vec::new(),
        }
    }
}

impl Playback {
    pub fn position(&self) -> u32 {
        let run = if self.playing { self.at.elapsed().as_millis() as u32 } else { 0 };
        let end = self.track.as_ref().map_or(0, |t| t.duration_ms);
        (self.position_ms + run).min(end)
    }
}

/// Measures the time a song was really audible, without pauses and buffering.
#[derive(Default)]
struct Listen {
    song: Option<(Arc<Track>, i64)>,
    heard: Duration,
    since: Option<Instant>,
}

impl Listen {
    fn begin(&mut self, t: &Arc<Track>) {
        *self = Listen { song: Some((t.clone(), chrono::Utc::now().timestamp())), ..Default::default() };
    }
    fn play(&mut self, now: Instant) {
        self.since.get_or_insert(now);
    }
    fn pause(&mut self, now: Instant) {
        if let Some(s) = self.since.take() {
            self.heard += now - s;
        }
    }
    fn finish(&mut self, now: Instant) -> Option<Play> {
        self.pause(now);
        let heard_ms = std::mem::take(&mut self.heard).as_millis() as u64;
        let (track, started_at) = self.song.take()?;
        (heard_ms >= 1000).then_some(Play { track, started_at, heard_ms })
    }
}

pub(crate) enum Sound {
    /// A `load` was accepted; later messages belong to it.
    Accepted,
    Loading(u32),
    Playing(u32),
    Paused(u32),
    Position(u32),
    PreloadNow,
    Ended,
    Unavailable,
}

enum Output {
    None,
    Spotify {
        session: Session,
        player: Arc<Player>,
        mixer: Arc<dyn Mixer>,
    },
    #[cfg(any(test, feature = "demo"))]
    Silent(mpsc::UnboundedSender<crate::fake::Tape>),
}

pub struct Engine {
    paths: Paths,
    settings: Settings,
    store: Arc<Store>,
    emit: Emit,
    queue: Queue,
    out: Output,
    silent: bool,
    listen: Listen,
    state: Playback,
    /// Loads that the player has not confirmed yet. Until then its messages are about an older song.
    pending: u32,
    failures: u32,
    retry_at: Option<Instant>,
    /// (generation, message); a replaced player keeps talking for a moment.
    sound_tx: mpsc::UnboundedSender<(u32, Sound)>,
    generation: u32,
}

impl Engine {
    /// `silent` replaces the player with a clock, for the demo and the tests.
    pub fn start(
        paths: Paths,
        settings: Settings,
        store: Arc<Store>,
        emit: Emit,
        silent: bool,
    ) -> mpsc::UnboundedSender<Control> {
        let (tx, rx) = mpsc::unbounded_channel();
        let (sound_tx, sound_rx) = mpsc::unbounded_channel();
        let state = Playback { volume: settings.volume, ..Default::default() };
        let engine = Engine {
            paths,
            settings,
            store,
            emit,
            queue: Queue::default(),
            out: Output::None,
            silent,
            listen: Listen::default(),
            state,
            pending: 0,
            failures: 0,
            retry_at: None,
            sound_tx,
            generation: 0,
        };
        tokio::spawn(engine.run(rx, sound_rx));
        tx
    }

    async fn run(
        mut self,
        mut controls: mpsc::UnboundedReceiver<Control>,
        mut sounds: mpsc::UnboundedReceiver<(u32, Sound)>,
    ) {
        if self.silent || self.has_login() {
            if let Err(e) = self.connect().await {
                self.fail("Wiedergabe nicht verbunden", &e);
            }
        } else {
            (self.emit)(Evt::PlaybackLogin(false));
        }
        self.publish();
        let mut tick = tokio::time::interval(Duration::from_secs(3));
        loop {
            tokio::select! {
                c = controls.recv() => match c {
                    None => break,
                    Some(Control::Quit(done)) => {
                        self.stop();
                        let _ = done.send(());
                        break;
                    }
                    Some(c) => {
                        if let Err(e) = self.control(c).await {
                            self.fail("Wiedergabe", &e);
                        }
                        self.publish();
                    }
                },
                Some((generation, s)) = sounds.recv() => {
                    if generation == self.generation {
                        if let Err(e) = self.sound(s).await {
                            self.fail("Wiedergabe", &e);
                        }
                        self.publish();
                    }
                }
                _ = tick.tick() => self.watch().await,
            }
        }
    }

    fn fail(&mut self, what: &str, e: &anyhow::Error) {
        log::error!("{what}: {e:#}");
        self.state.loading = false;
        (self.emit)(Evt::Notice(Tone::Bad, format!("{what}: {e:#}")));
    }

    fn publish(&mut self) {
        let (manual, upcoming) = self.queue.upcoming(200);
        self.state.manual = manual;
        self.state.upcoming = upcoming;
        self.state.shuffle = self.queue.shuffle;
        self.state.repeat = self.queue.repeat;
        self.state.track = self.queue.current().cloned();
        (self.emit)(Evt::Playback(Box::new(self.state.clone())));
    }

    // ---- connection -------------------------------------------------------------------------

    fn cache(&self) -> Result<Cache> {
        let mb = self.settings.audio_cache_mb;
        let audio = (mb > 0).then(|| self.paths.audio_cache());
        Ok(Cache::new(Some(self.paths.credentials_dir()), None, audio, Some(mb << 20))?)
    }

    fn has_login(&self) -> bool {
        self.cache().is_ok_and(|c| c.credentials().is_some())
    }

    async fn connect(&mut self) -> Result<()> {
        if self.silent {
            #[cfg(any(test, feature = "demo"))]
            if matches!(self.out, Output::None) {
                self.out = Output::Silent(crate::fake::tape(self.sounds()));
            }
            (self.emit)(Evt::PlaybackLogin(true));
            return Ok(());
        }
        let Some(credentials) = self.cache()?.credentials() else {
            (self.emit)(Evt::PlaybackLogin(false));
            bail!("Bitte zuerst die Wiedergabe in den Einstellungen anmelden");
        };
        self.open_session(credentials).await
    }

    async fn open_session(&mut self, credentials: Credentials) -> Result<()> {
        let config = SessionConfig { device_id: self.settings.device_id.clone(), ..Default::default() };
        let session = Session::new(config, Some(self.cache()?));
        tokio::time::timeout(Duration::from_secs(25), session.connect(credentials, true))
            .await
            .map_err(|_| anyhow!("Spotify antwortet nicht"))?
            .map_err(|e| anyhow!("Spotify lehnt die Verbindung ab: {e}"))?;
        match &mut self.out {
            Output::Spotify { session: old, player, .. } if !player.is_invalid() => {
                old.shutdown();
                player.set_session(session.clone());
                *old = session;
            }
            _ => self.open_player(session)?,
        }
        self.retry_at = None;
        (self.emit)(Evt::PlaybackLogin(true));
        Ok(())
    }

    fn open_player(&mut self, session: Session) -> Result<()> {
        let config = PlayerConfig {
            bitrate: match self.settings.bitrate {
                96 => Bitrate::Bitrate96,
                160 => Bitrate::Bitrate160,
                _ => Bitrate::Bitrate320,
            },
            normalisation: self.settings.normalise,
            ..Default::default()
        };
        let open_mixer = mixer::find(None).ok_or_else(|| anyhow!("Kein Mixer"))?;
        let mixer = open_mixer(MixerConfig::default())?;
        mixer.set_volume(to_u16(self.state.volume));
        let open_sink = audio_backend::find(None).ok_or_else(|| anyhow!("Keine Audioausgabe"))?;
        let player = Player::new(config, session.clone(), mixer.get_soft_volume(), move || {
            open_sink(None, AudioFormat::default())
        });
        let mut events = player.get_player_event_channel();
        let say = self.sounds();
        tokio::spawn(async move {
            while let Some(e) = events.recv().await {
                use PlayerEvent as P;
                let s = match e {
                    P::PlayRequestIdChanged { .. } => Sound::Accepted,
                    P::Loading { position_ms, .. } => Sound::Loading(position_ms),
                    P::Playing { position_ms, .. } => Sound::Playing(position_ms),
                    P::Paused { position_ms, .. } => Sound::Paused(position_ms),
                    P::PositionCorrection { position_ms, .. } | P::Seeked { position_ms, .. } => {
                        Sound::Position(position_ms)
                    }
                    P::TimeToPreloadNextTrack { .. } => Sound::PreloadNow,
                    P::EndOfTrack { .. } => Sound::Ended,
                    P::Unavailable { .. } => Sound::Unavailable,
                    _ => continue,
                };
                say(s);
            }
        });
        self.pending = 0;
        self.out = Output::Spotify { session, player, mixer };
        Ok(())
    }

    /// A new generation: messages from any earlier player are ignored from here on.
    fn sounds(&mut self) -> impl Fn(Sound) + Send + Sync + 'static {
        self.generation += 1;
        let (tx, generation) = (self.sound_tx.clone(), self.generation);
        move |s| {
            let _ = tx.send((generation, s));
        }
    }

    fn healthy(&self) -> bool {
        match &self.out {
            Output::None => false,
            Output::Spotify { session, player, .. } => !session.is_invalid() && !player.is_invalid(),
            #[cfg(any(test, feature = "demo"))]
            Output::Silent(_) => true,
        }
    }

    /// Reconnects in the background after network loss or standby.
    async fn watch(&mut self) {
        if matches!(self.out, Output::None) || self.healthy() || self.retry_at.is_some_and(|t| t > Instant::now()) {
            return;
        }
        if let Output::Spotify { player, .. } = &self.out
            && player.is_invalid()
        {
            // The audio device could not be opened or vanished. Retrying in a loop would not help.
            self.stop();
            self.out = Output::None;
            self.fail(
                "Audioausgabe",
                &anyhow!("Kein nutzbares Ausgabegerät. Nach dem Anschließen einfach erneut abspielen."),
            );
            self.publish();
            return;
        }
        self.retry_at = Some(Instant::now() + Duration::from_secs(20));
        match self.connect().await {
            Ok(()) => log::info!("reconnected"),
            Err(e) => log::warn!("reconnect: {e:#}"),
        }
    }

    // ---- control ----------------------------------------------------------------------------

    async fn control(&mut self, c: Control) -> Result<()> {
        match c {
            Control::Play { tracks, start } => {
                let t = self.queue.set(tracks, start);
                if t.is_none() {
                    bail!("Hier ist nichts Abspielbares");
                }
                self.failures = 0;
                self.load(t, 0).await?;
            }
            Control::Enqueue(tracks) => {
                let n = self.queue.enqueue(tracks);
                if self.queue.current().is_none() {
                    let t = self.queue.advance(false);
                    self.load(t, 0).await?;
                } else {
                    let text = if n == 1 { "1 Song eingereiht".into() } else { format!("{n} Songs eingereiht") };
                    (self.emit)(Evt::Notice(Tone::Good, text));
                }
            }
            Control::Jump(i) => {
                let t = self.queue.jump(i);
                self.load(t, 0).await?;
            }
            Control::Unqueue(i) => self.queue.remove(i),
            Control::Next => {
                let t = self.queue.advance(false);
                self.load(t, 0).await?;
            }
            Control::Previous if self.state.position() > 3000 => self.seek(0),
            Control::Previous => {
                let t = self.queue.back();
                self.load(t, 0).await?;
            }
            Control::Toggle => self.toggle().await?,
            Control::Seek(ms) => self.seek(ms),
            Control::Volume(v) => {
                self.state.volume = v.clamp(0.0, 1.0);
                if let Output::Spotify { mixer, .. } = &self.out {
                    mixer.set_volume(to_u16(self.state.volume));
                }
            }
            Control::Shuffle(on) => self.queue.set_shuffle(on),
            Control::Repeat(r) => self.queue.repeat = r,
            Control::Login(token) => {
                if let Err(e) = self.open_session(Credentials::with_access_token(token)).await {
                    (self.emit)(Evt::LoginFailed(format!("Wiedergabe: {e:#}")));
                    return Err(e);
                }
                (self.emit)(Evt::Notice(Tone::Good, "Wiedergabe ist bereit".into()));
            }
            Control::Logout => {
                self.stop();
                if let Output::Spotify { session, .. } = &self.out {
                    session.shutdown();
                }
                self.out = Output::None;
                let _ = std::fs::remove_dir_all(self.paths.credentials_dir());
                (self.emit)(Evt::PlaybackLogin(false));
            }
            Control::Settings(s) => {
                let audio = (s.bitrate, s.normalise) != (self.settings.bitrate, self.settings.normalise);
                self.settings = s;
                if audio {
                    self.reopen().await?;
                }
            }
            Control::ReopenAudio => self.reopen().await?,
            Control::Quit(_) => unreachable!("handled by run"),
        }
        Ok(())
    }

    async fn toggle(&mut self) -> Result<()> {
        if self.queue.current().is_none() {
            return Ok(());
        }
        let was_playing = self.state.playing;
        if !was_playing && (!self.healthy() || self.listen.song.is_none()) {
            // After standby or at the end of the list there is nothing to resume: load again.
            let at = self.state.position();
            let t = self.queue.current().cloned();
            let end = t.as_ref().map_or(0, |t| t.duration_ms);
            return self.load(t, if at + 1000 >= end { 0 } else { at }).await;
        }
        match &self.out {
            Output::None => {}
            Output::Spotify { player, .. } if was_playing => player.pause(),
            Output::Spotify { player, .. } => player.play(),
            #[cfg(any(test, feature = "demo"))]
            Output::Silent(tape) => drop(tape.send(crate::fake::Tape::Play(!was_playing))),
        }
        Ok(())
    }

    fn seek(&mut self, ms: u32) {
        match &self.out {
            Output::None => return,
            Output::Spotify { player, .. } => player.seek(ms),
            #[cfg(any(test, feature = "demo"))]
            Output::Silent(tape) => drop(tape.send(crate::fake::Tape::Seek(ms))),
        }
        self.set_position(ms);
    }

    fn set_position(&mut self, ms: u32) {
        self.state.position_ms = ms;
        self.state.at = Instant::now();
    }

    async fn reopen(&mut self) -> Result<()> {
        let Output::Spotify { session, player, .. } = &self.out else { return Ok(()) };
        let (session, at, playing) = (session.clone(), self.state.position(), self.state.playing);
        player.stop();
        self.open_player(session)?;
        if playing {
            self.load(self.queue.current().cloned(), at).await?;
        } else {
            self.finish_listen();
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.finish_listen();
        if let Output::Spotify { player, .. } = &self.out {
            player.stop();
        }
        self.state.playing = false;
        self.state.loading = false;
    }

    fn finish_listen(&mut self) {
        if let Some(p) = self.listen.finish(Instant::now())
            && self.settings.record_history
            && let Err(e) = self.store.add_play(&p)
        {
            log::error!("history: {e:#}");
        }
    }

    async fn load(&mut self, t: Option<Arc<Track>>, at: u32) -> Result<()> {
        self.finish_listen();
        let Some(t) = t else {
            self.stop();
            self.set_position(0);
            return Ok(());
        };
        self.set_position(at);
        self.state.playing = false;
        self.state.loading = true;
        self.publish();
        if !self.healthy() {
            self.connect().await?;
        }
        self.pending += 1;
        match &self.out {
            Output::None => {}
            Output::Spotify { player, .. } => player.load(SpotifyUri::from_uri(&t.uri)?, true, at),
            #[cfg(any(test, feature = "demo"))]
            Output::Silent(tape) => drop(tape.send(crate::fake::Tape::Load(t.duration_ms, at))),
        }
        self.listen.begin(&t);
        Ok(())
    }

    // ---- messages from the player -----------------------------------------------------------

    async fn sound(&mut self, s: Sound) -> Result<()> {
        if matches!(s, Sound::Accepted) {
            self.pending = self.pending.saturating_sub(1);
            return Ok(());
        }
        if self.pending > 0 {
            return Ok(());
        }
        match s {
            Sound::Accepted => {}
            Sound::Loading(ms) => {
                self.listen.pause(Instant::now());
                self.state.loading = true;
                self.set_position(ms);
            }
            Sound::Playing(ms) => {
                self.listen.play(Instant::now());
                self.failures = 0;
                self.state.playing = true;
                self.state.loading = false;
                self.set_position(ms);
            }
            Sound::Paused(ms) => {
                self.listen.pause(Instant::now());
                self.state.playing = false;
                self.state.loading = false;
                self.set_position(ms);
            }
            Sound::Position(ms) => self.set_position(ms),
            Sound::PreloadNow => {
                if let (Some(t), Output::Spotify { player, .. }) = (self.queue.peek(true), &self.out) {
                    player.preload(SpotifyUri::from_uri(&t.uri)?);
                }
            }
            Sound::Ended => {
                let t = self.queue.advance(true);
                self.load(t, 0).await?;
            }
            Sound::Unavailable => {
                let name = self.queue.current().map(|t| t.name.clone()).unwrap_or_default();
                self.failures += 1;
                if !self.healthy() && self.failures == 1 {
                    let at = self.state.position();
                    return self.load(self.queue.current().cloned(), at).await;
                }
                let next = if self.failures < 3 { self.queue.advance(false) } else { None };
                (self.emit)(Evt::Notice(Tone::Bad, format!("„{name}“ lässt sich nicht abspielen")));
                self.load(next, 0).await?;
            }
        }
        Ok(())
    }
}

fn to_u16(v: f32) -> u16 {
    (v.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_audible_time_counts() {
        let t0 = Instant::now();
        let s = |n| t0 + Duration::from_secs(n);
        let mut l = Listen::default();
        l.begin(&Arc::new(Track::default()));
        l.play(s(0));
        l.play(s(5)); // position update, not a restart
        l.pause(s(10));
        l.play(s(60));
        assert_eq!(l.finish(s(65)).unwrap().heard_ms, 15_000);
        assert!(l.finish(s(70)).is_none());
    }
}
