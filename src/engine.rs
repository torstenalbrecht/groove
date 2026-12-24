//! Playback: owns the queue, tells Soloist what to play and records what was heard.

use crate::backend::{Emit, Evt, Tone};
use crate::config::{Paths, Settings};
use crate::files::FilePlayer;
use crate::model::{Kind, Track};
use crate::queue::{Queue, Repeat};
use crate::soloist::{self, Order, Setup, StartError, Step};
use crate::store::{Play, Store};
use anyhow::{Context, Result, anyhow, bail};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

const NOT_PAIRED: &str = "Bitte zuerst in der Spotify-App das Gerät „Groove“ auswählen, siehe Einstellungen";
/// Soloist needs a moment after its start until it is connected to Spotify again.
const RESTORE_LIMIT: Duration = Duration::from_secs(10);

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
    /// A freshly installed or updated Soloist.
    Installed(Setup),
    /// API key for Soloist; not kept by Groove.
    Key(String),
    Logout,
    Settings(Settings),
    Restart,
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
    Ended,
    Unavailable,
    /// Playback now belongs to somebody else, or was called off before it began.
    Released {
        elsewhere: bool,
    },
    /// Soloist is reachable; `true` if it is connected to a Spotify account.
    Ready(bool),
    Gone {
        expired: bool,
        why: String,
    },
}

enum Output {
    None,
    Soloist {
        player: soloist::Player,
        paired: bool,
    },
    #[cfg(any(test, feature = "demo"))]
    Silent(mpsc::UnboundedSender<crate::fake::Tape>),
}

/// Who is (or was last) in charge of the sound.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Deck {
    Spotify,
    Files,
}

/// Marks messages from the file player, which is never replaced.
const FILES: u32 = u32::MAX;

pub struct Engine {
    paths: Paths,
    settings: Settings,
    setup: Setup,
    store: Arc<Store>,
    emit: Emit,
    queue: Queue,
    out: Output,
    files: FilePlayer,
    deck: Deck,
    #[cfg_attr(not(any(test, feature = "demo")), expect(dead_code, reason = "only the demo and the tests are silent"))]
    silent: bool,
    listen: Listen,
    state: Playback,
    /// Loads that the player has not confirmed yet. Until then its messages are about an older song.
    pending: [u32; 2],
    failures: u32,
    retry_at: Option<Instant>,
    started_at: Instant,
    broke_at: Option<Instant>,
    /// Start here as soon as Soloist has restored its Spotify session.
    waiting: Option<u32>,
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
        let say = sound_tx.clone();
        let files = FilePlayer::start(settings.volume, settings.normalise, silent, move |s| {
            let _ = say.send((FILES, s));
        });
        let engine = Engine {
            files,
            deck: Deck::Spotify,
            setup: Setup::read(&paths),
            paths,
            settings,
            store,
            emit,
            queue: Queue::default(),
            out: Output::None,
            silent,
            listen: Listen::default(),
            state,
            pending: [0; 2],
            failures: 0,
            retry_at: None,
            started_at: Instant::now(),
            broke_at: None,
            waiting: None,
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
        if let Err(e) = self.connect().await {
            log::warn!("soloist: {e:#}");
        }
        self.remind();
        self.publish();
        let mut tick = tokio::time::interval(Duration::from_secs(3));
        loop {
            tokio::select! {
                c = controls.recv() => match c {
                    None => break,
                    Some(Control::Quit(done)) => {
                        self.stop();
                        self.close().await;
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
                    if generation == self.generation || generation == FILES {
                        let deck = if generation == FILES { Deck::Files } else { Deck::Spotify };
                        if let Err(e) = self.sound(s, deck).await {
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

    // ---- Soloist ------------------------------------------------------------------------------

    fn step(&self, s: Step) {
        (self.emit)(Evt::Player(s));
    }

    fn ready(&self) -> Step {
        Step::Ready { days_left: self.setup.days_left() }
    }

    fn remind(&self) {
        if let Some(d) = self.setup.days_left().filter(|d| (0..=10).contains(d) && self.setup.program.is_some()) {
            let when = match d {
                0 => "heute".to_owned(),
                1 => "morgen".to_owned(),
                d => format!("in {d} Tagen"),
            };
            let text = format!("Soloist läuft {when} ab. In den Einstellungen lässt es sich aktualisieren.");
            (self.emit)(Evt::Notice(Tone::Bad, text));
        }
    }

    /// Starts Soloist if everything it needs is there. The interface learns about every outcome.
    async fn connect(&mut self) -> Result<()> {
        #[cfg(any(test, feature = "demo"))]
        if self.silent {
            if matches!(self.out, Output::None) {
                self.out = Output::Silent(crate::fake::tape(self.sounds()));
            }
            self.step(self.ready());
            return Ok(());
        }
        self.close().await;
        if self.setup.program.is_none() {
            self.step(Step::Missing);
            bail!("Bitte zuerst in den Einstellungen Soloist installieren");
        }
        if !self.setup.key {
            self.step(Step::NeedsKey);
            bail!("Für die Wiedergabe fehlt noch der API-Schlüssel, siehe Einstellungen");
        }
        self.step(Step::Starting);
        let say = self.sounds();
        match soloist::start(&self.setup, &self.paths, &self.settings, self.state.volume, say).await {
            Ok(player) => {
                if let Some(d) = player.expires_in {
                    let age = chrono::Duration::days(soloist::LIFETIME_DAYS - d);
                    self.setup.built = Some(chrono::Local::now().date_naive() - age);
                    self.setup.write(&self.paths)?;
                }
                self.pending[Deck::Spotify as usize] = 0;
                self.out = Output::Soloist { paired: player.paired_at_start, player };
                self.retry_at = None;
                self.started_at = Instant::now();
                self.drop_old_versions();
                Ok(())
            }
            Err(StartError::Expired) => {
                self.step(Step::Expired);
                bail!("Soloist ist abgelaufen. In den Einstellungen lässt es sich mit einem Klick aktualisieren");
            }
            Err(StartError::Other(e)) => {
                self.step(Step::Failed(format!("{e:#}")));
                Err(e)
            }
        }
    }

    async fn close(&mut self) {
        if let Output::Soloist { player, .. } = std::mem::replace(&mut self.out, Output::None) {
            // Whatever it still says is outdated.
            self.generation += 1;
            player.quit().await;
        }
    }

    fn drop_old_versions(&self) {
        let Ok(dir) = std::fs::read_dir(self.paths.soloist_programs()) else { return };
        for d in dir.flatten().map(|d| d.path()) {
            if !self.setup.program.as_ref().is_some_and(|p| p.starts_with(&d)) {
                let _ = std::fs::remove_dir_all(d);
            }
        }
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
            Output::Soloist { player, paired } => *paired && player.alive(),
            #[cfg(any(test, feature = "demo"))]
            Output::Silent(_) => true,
        }
    }

    /// Restarts Soloist once if it broke down.
    async fn watch(&mut self) {
        if self.waiting.is_some() && self.started_at.elapsed() > RESTORE_LIMIT {
            self.waiting = None;
            self.fail("Wiedergabe", &anyhow!(NOT_PAIRED));
            self.publish();
        }
        if self.retry_at.is_some_and(|t| t <= Instant::now()) {
            self.retry_at = None;
            if let Err(e) = self.connect().await {
                log::warn!("restart: {e:#}");
            }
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
                self.files.send(Order::Volume(self.state.volume));
                if let Output::Soloist { player, .. } = &self.out {
                    player.send(Order::Volume(self.state.volume));
                }
            }
            Control::Shuffle(on) => self.queue.set_shuffle(on),
            Control::Repeat(r) => self.queue.repeat = r,
            Control::Installed(new) => {
                let (at, playing) = (self.state.position(), self.streaming());
                self.stop_stream();
                self.setup = Setup { key: self.setup.key, ..new };
                self.setup.write(&self.paths)?;
                (self.emit)(Evt::Notice(Tone::Good, "Soloist ist auf dem neuesten Stand".into()));
                if !self.setup.key {
                    self.step(Step::NeedsKey);
                    return Ok(());
                }
                self.connect().await?;
                if playing {
                    self.load(self.queue.current().cloned(), at).await?;
                }
            }
            Control::Key(key) => {
                let program = self.setup.program.clone().context("Soloist ist nicht installiert")?;
                self.stop_stream();
                self.close().await;
                let data = self.paths.soloist_data();
                std::fs::create_dir_all(&data)?;
                if let Err(e) = soloist::save_key(&program, &data, key.trim()).await {
                    self.step(Step::NeedsKey);
                    return Err(e);
                }
                self.setup.key = true;
                self.setup.write(&self.paths)?;
                self.connect().await?;
            }
            Control::Logout => {
                self.stop_stream();
                self.close().await;
                // Removes the key and the session. The program itself can stay.
                let _ = std::fs::remove_dir_all(self.paths.soloist_data());
                self.setup.key = false;
                self.setup.write(&self.paths)?;
                self.step(if self.setup.program.is_some() { Step::NeedsKey } else { Step::Missing });
            }
            Control::Settings(s) => {
                let sound = |s: &Settings| (s.normalise, s.audio_cache_mb);
                let restart = sound(&s) != sound(&self.settings) && matches!(self.out, Output::Soloist { .. });
                self.settings = s;
                self.files.set_normalise(self.settings.normalise);
                if restart {
                    self.restart().await?;
                }
            }
            Control::Restart => self.restart().await?,
            Control::Quit(_) => unreachable!("handled by run"),
        }
        Ok(())
    }

    async fn toggle(&mut self) -> Result<()> {
        if self.queue.current().is_none() {
            return Ok(());
        }
        let was_playing = self.state.playing;
        let able = self.deck == Deck::Files || self.healthy();
        if !was_playing && (!able || self.listen.song.is_none()) {
            // After standby or at the end of the list there is nothing to resume: load again.
            let at = self.state.position();
            let t = self.queue.current().cloned();
            let end = t.as_ref().map_or(0, |t| t.duration_ms);
            return self.load(t, if at + 1000 >= end { 0 } else { at }).await;
        }
        if self.deck == Deck::Files {
            self.files.send(Order::Play(!was_playing));
            return Ok(());
        }
        match &self.out {
            Output::None => {}
            Output::Soloist { player, .. } => player.send(Order::Play(!was_playing)),
            #[cfg(any(test, feature = "demo"))]
            Output::Silent(tape) => drop(tape.send(crate::fake::Tape::Play(!was_playing))),
        }
        Ok(())
    }

    fn seek(&mut self, ms: u32) {
        if self.deck == Deck::Files {
            self.files.send(Order::Seek(ms));
            return self.set_position(ms);
        }
        match &self.out {
            Output::None => return,
            Output::Soloist { player, .. } => player.send(Order::Seek(ms)),
            #[cfg(any(test, feature = "demo"))]
            Output::Silent(tape) => drop(tape.send(crate::fake::Tape::Seek(ms))),
        }
        self.set_position(ms);
    }

    fn set_position(&mut self, ms: u32) {
        self.state.position_ms = ms;
        self.state.at = Instant::now();
    }

    async fn restart(&mut self) -> Result<()> {
        let (at, playing) = (self.state.position(), self.streaming());
        self.stop_stream();
        self.connect().await?;
        if playing {
            self.load(self.queue.current().cloned(), at).await?;
        }
        Ok(())
    }

    fn streaming(&self) -> bool {
        self.deck == Deck::Spotify && self.state.playing
    }

    /// Own files play on while Soloist is being set up.
    fn stop_stream(&mut self) {
        if self.deck == Deck::Spotify {
            self.stop();
        }
    }

    fn silence(&self, deck: Deck) {
        match (deck, &self.out) {
            (Deck::Files, _) => self.files.send(Order::Stop),
            (Deck::Spotify, Output::None) => {}
            (Deck::Spotify, Output::Soloist { player, .. }) => player.send(Order::Stop),
            #[cfg(any(test, feature = "demo"))]
            (Deck::Spotify, Output::Silent(tape)) => drop(tape.send(crate::fake::Tape::Stop)),
        }
    }

    fn stop(&mut self) {
        self.finish_listen();
        self.silence(Deck::Files);
        self.silence(Deck::Spotify);
        self.waiting = None;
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
        self.waiting = None;
        let deck = if t.kind == Kind::File { Deck::Files } else { Deck::Spotify };
        if deck != self.deck {
            self.silence(self.deck);
            self.deck = deck;
        }
        if deck == Deck::Files {
            self.pending[deck as usize] += 1;
            self.files.send(Order::Load { uri: t.uri.clone(), at, duration: t.duration_ms });
            self.listen.begin(&t);
            return Ok(());
        }
        let running = matches!(&self.out, Output::Soloist { player, .. } if player.alive());
        if !self.healthy() && !running {
            self.connect().await?;
        }
        if !self.healthy() {
            if self.started_at.elapsed() > RESTORE_LIMIT {
                bail!(NOT_PAIRED);
            }
            self.waiting = Some(at);
            return Ok(());
        }
        self.pending[deck as usize] += 1;
        match &self.out {
            Output::None => {}
            Output::Soloist { player, .. } => {
                player.send(Order::Load { uri: t.uri.clone(), at, duration: t.duration_ms });
            }
            #[cfg(any(test, feature = "demo"))]
            Output::Silent(tape) => drop(tape.send(crate::fake::Tape::Load(t.duration_ms, at))),
        }
        self.listen.begin(&t);
        Ok(())
    }

    // ---- messages from the player -----------------------------------------------------------

    async fn sound(&mut self, s: Sound, from: Deck) -> Result<()> {
        let pending = &mut self.pending[from as usize];
        if matches!(s, Sound::Accepted) {
            *pending = pending.saturating_sub(1);
            return Ok(());
        }
        let outdated = *pending > 0 || from != self.deck;
        match s {
            Sound::Accepted => {}
            Sound::Ready(now) => {
                if let Output::Soloist { paired, player } = &mut self.out {
                    *paired = now;
                    if now {
                        // Soloist refuses this before it is connected to an account.
                        player.send(Order::Volume(self.state.volume));
                    }
                }
                self.step(if now { self.ready() } else { Step::Pairing });
                if now && let Some(at) = self.waiting.take() {
                    self.load(self.queue.current().cloned(), at).await?;
                }
            }
            Sound::Gone { expired, why } => {
                if self.deck == Deck::Spotify {
                    let at = self.state.position();
                    self.stop();
                    self.set_position(at);
                }
                self.out = Output::None;
                self.pending[Deck::Spotify as usize] = 0;
                if expired {
                    self.step(Step::Expired);
                } else {
                    self.step(Step::Failed(why));
                    // Try again, but not in a loop.
                    if self.broke_at.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                        self.retry_at = Some(Instant::now() + Duration::from_secs(1));
                    }
                    self.broke_at = Some(Instant::now());
                }
                bail!("Soloist hat sich unerwartet beendet");
            }
            _ if outdated => {}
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
            Sound::Released { elsewhere } => {
                let at = self.state.position();
                self.finish_listen();
                self.state.playing = false;
                self.state.loading = false;
                self.set_position(at);
                if elsewhere {
                    let text = "Spotify spielt jetzt auf Wunsch einer anderen App etwas anderes";
                    (self.emit)(Evt::Notice(Tone::Good, text.into()));
                }
            }
            Sound::Ended => {
                let t = self.queue.advance(true);
                self.load(t, 0).await?;
            }
            Sound::Unavailable => {
                let name = self.queue.current().map(|t| t.name.clone()).unwrap_or_default();
                self.failures += 1;
                if from == Deck::Spotify && !self.healthy() && self.failures == 1 {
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
