//! Spotify Soloist: Spotify's own player without a window. Groove installs it on request,
//! runs it as a child process and controls it through its local WebSocket.
//!
//! Soloist has a queue and recommendations of its own. Groove uses neither: it starts every
//! song by itself, just before the previous one ends.

use crate::config::{self, Paths, Settings};
use crate::engine::Sound;
use anyhow::{Context, Result, anyhow, bail};
use chrono::NaiveDate;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

pub const KEY_PAGE: &str = "https://developer.spotify.com/dashboard/soloist";
/// Spotify's builds stop working 90 days after they were made and then exit with code 10.
pub const LIFETIME_DAYS: i64 = 90;
const EXPIRED: i32 = 10;
/// Start the next song this long before the end, so that no recommendation slips in.
const HANDOVER: Duration = Duration::from_millis(150);
const START_LIMIT: Duration = Duration::from_secs(12);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Spotify's download for this computer, if there is one.
pub fn download_url() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "https://soloist-builds.spotifycdn.com/soloist_release_osx_arm64.tar.gz",
        ("linux", "x86_64") => "https://soloist-builds.spotifycdn.com/soloist_release_linux_x86_64.tar.gz",
        ("linux", "aarch64") => "https://soloist-builds.spotifycdn.com/soloist_release_linux_aarch64.tar.gz",
        ("linux", "arm") => "https://soloist-builds.spotifycdn.com/soloist_release_linux_armv7l.tar.gz",
        _ => return None,
    })
}

/// What Groove knows about the installation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Setup {
    pub program: Option<PathBuf>,
    /// A key was handed to Soloist. The key itself is stored by Soloist only.
    pub key: bool,
    pub built: Option<NaiveDate>,
}

impl Setup {
    pub fn read(paths: &Paths) -> Self {
        let mut s: Setup = config::read_json(&paths.player()).unwrap_or_default();
        if s.program.as_ref().is_some_and(|p| !p.is_file()) {
            s.program = None;
        }
        s
    }

    pub fn write(&self, paths: &Paths) -> Result<()> {
        config::write_json(&paths.player(), self)
    }

    pub fn days_left(&self) -> Option<i64> {
        let end = self.built? + chrono::Duration::days(LIFETIME_DAYS);
        Some((end - chrono::Local::now().date_naive()).num_days())
    }
}

/// How far the player is set up, as shown in the settings.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Missing,
    NeedsKey,
    Starting,
    /// Running, but the user still has to pick it once in the Spotify app.
    Pairing,
    Ready {
        days_left: Option<i64>,
    },
    Expired,
    Failed(String),
}

// ---- installation -----------------------------------------------------------------------------

#[derive(Debug)]
pub enum InstallError {
    /// The download runs, but does not carry Spotify's signature. The user decides.
    Unsigned(String),
    Other(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for InstallError {
    fn from(e: E) -> Self {
        InstallError::Other(e.into())
    }
}

/// Downloads the current build next to the old one and returns it once it has proved to run.
pub async fn install(http: &reqwest::Client, url: &str, root: &Path, trust: bool) -> Result<Setup, InstallError> {
    let raw = http
        .get(url)
        .timeout(Duration::from_secs(900))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .context("Soloist lässt sich nicht laden")?
        .bytes()
        .await
        .context("Der Download ist abgebrochen")?;
    let dir = root.join(chrono::Utc::now().format("%Y%m%d-%H%M%S-%3f").to_string());
    let r = unpack_and_check(raw.to_vec(), &dir, trust).await;
    if r.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    r
}

async fn unpack_and_check(raw: Vec<u8>, dir: &Path, trust: bool) -> Result<Setup, InstallError> {
    let to = dir.to_owned();
    let program = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        std::fs::create_dir_all(&to)?;
        // `unpack` refuses entries that would leave the folder.
        tar::Archive::new(flate2::read::GzDecoder::new(raw.as_slice()))
            .unpack(&to)
            .context("Das geladene Paket ist beschädigt")?;
        find_program(&to, 3).context("Im geladenen Paket fehlt das Programm „soloist“")
    })
    .await??;
    if !trust {
        check_signature(&program).await.map_err(InstallError::Unsigned)?;
    }
    let run = Command::new(&program).arg("--version").kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .map_err(|_| anyhow!("Das geladene Soloist antwortet nicht"))?
        .context("Das geladene Soloist lässt sich nicht starten")?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(EXPIRED) {
        return Err(anyhow!("Spotify bietet zurzeit nur eine abgelaufene Version an").into());
    }
    if !out.status.success() {
        return Err(anyhow!("Das geladene Soloist startet nicht: {}", text.trim()).into());
    }
    log::info!("installed: {}", text.trim());
    Ok(Setup { program: Some(program), key: false, built: build_date(&text, chrono::Local::now().date_naive()) })
}

fn find_program(dir: &Path, depth: u32) -> Option<PathBuf> {
    let entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).collect();
    entries
        .iter()
        .find(|p| p.file_name().is_some_and(|n| n == "soloist") && p.is_file())
        .cloned()
        .or_else(|| entries.iter().filter(|p| depth > 0 && p.is_dir()).find_map(|p| find_program(p, depth - 1)))
}

/// macOS can tell who built a program. Elsewhere the encrypted download has to do.
async fn check_signature(program: &Path) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let run = |args: &[&str]| Command::new("/usr/bin/codesign").args(args).arg(program).output();
    let valid = run(&["--verify", "--strict", "-R=anchor apple generic"]).await.map_err(|e| e.to_string())?;
    if !valid.status.success() {
        return Err(String::from_utf8_lossy(&valid.stderr).trim().to_owned());
    }
    let info = run(&["-dvv"]).await.map_err(|e| e.to_string())?;
    let info = String::from_utf8_lossy(&info.stderr).into_owned();
    if signed_by_spotify(&info) {
        return Ok(());
    }
    let by = info.lines().find(|l| l.starts_with("Authority=")).unwrap_or("Authority=unbekannt");
    Err(format!("Signiert von: {}", by.trim_start_matches("Authority=")))
}

fn signed_by_spotify(info: &str) -> bool {
    info.lines().any(|l| l.starts_with("Authority=Developer ID Application: Spotify"))
}

/// The first plausible date in the output of `--version`.
fn build_date(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    let words: Vec<&str> =
        text.split(|c: char| c.is_whitespace() || "()[],;".contains(c)).filter(|w| !w.is_empty()).collect();
    // `2026-12-01T10:00:00Z` or the C compiler's `Dec  1 2026`.
    let iso = words.iter().filter_map(|w| NaiveDate::parse_from_str(w.get(..10)?, "%Y-%m-%d").ok());
    // Soloist 2.1 prints `build 1798027372 (20261223)`.
    let compact = words.iter().filter(|w| w.len() == 8).filter_map(|w| NaiveDate::parse_from_str(w, "%Y%m%d").ok());
    let c_style = words.windows(3).filter_map(|w| NaiveDate::parse_from_str(&w.join(" "), "%b %d %Y").ok());
    iso.chain(compact)
        .chain(c_style)
        .find(|d| *d <= today + chrono::Duration::days(1) && *d > today - chrono::Duration::days(400))
}

/// Soloist says at every start how long it will still work.
fn expiry(line: &str) -> Option<i64> {
    line.split_once("expires in ")?.1.split_whitespace().next()?.parse().ok()
}

/// Hands the key to Soloist through its input, so that it never shows up in the process list.
pub async fn save_key(program: &Path, data: &Path, key: &str) -> Result<()> {
    if key.is_empty() || key.len() > 4096 || !key.chars().all(|c| c.is_ascii_graphic()) {
        bail!("Das sieht nicht nach einem API-Schlüssel aus");
    }
    let mut child = Command::new(program)
        .arg("setup-api-key")
        .arg("--data-dir")
        .arg(data)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Soloist lässt sich nicht starten")?;
    let mut input = child.stdin.take().context("Soloist nimmt keine Eingabe an")?;
    input.write_all(format!("{key}\n").as_bytes()).await?;
    drop(input);
    let out = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .map_err(|_| anyhow!("Soloist antwortet nicht"))??;
    if out.status.code() == Some(EXPIRED) {
        bail!("Soloist ist abgelaufen und muss zuerst aktualisiert werden");
    }
    if !out.status.success() {
        bail!("Soloist nimmt den Schlüssel nicht an: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

// ---- process ------------------------------------------------------------------------------------

#[derive(Debug)]
pub enum StartError {
    Expired,
    Other(anyhow::Error),
}

type Log = Arc<Mutex<VecDeque<String>>>;

struct Process {
    /// `None` if Soloist was still running from an earlier start of Groove.
    child: Option<Child>,
    data: PathBuf,
    log: Log,
}

impl Process {
    fn last_words(&self) -> String {
        let log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        log.back().cloned().unwrap_or_else(|| "ohne Begründung".into())
    }

    async fn stop(mut self) {
        let pid = match &self.child {
            Some(c) => c.id().map(|p| p.to_string()),
            None => std::fs::read_to_string(self.data.join("soloist.pid")).ok().map(|p| p.trim().to_owned()),
        };
        // Soloist cleans up after itself when asked politely.
        if cfg!(unix)
            && let Some(pid) = pid.filter(|p| p.parse::<u32>().is_ok_and(|p| p > 1))
        {
            let _ = Command::new("kill").args(["-TERM", &pid]).stderr(Stdio::null()).status().await;
        }
        if let Some(c) = &mut self.child
            && tokio::time::timeout(Duration::from_secs(2), c.wait()).await.is_err()
        {
            let _ = c.kill().await;
        }
    }
}

fn follow(stream: impl AsyncRead + Unpin + Send + 'static, log: Log) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            log::info!("soloist: {l}");
            let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
            log.push_back(l);
            if log.len() > 20 {
                log.pop_front();
            }
        }
    });
}

async fn dial(data: &Path) -> Result<(Socket, bool)> {
    let port: u16 = std::fs::read_to_string(data.join("ws.port"))?.trim().parse()?;
    let greet = async {
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}")).await?;
        // The first message is always `auth_state`; anything else is some other program.
        while let Some(m) = socket.next().await {
            if let Message::Text(t) = m? {
                let v: Value = serde_json::from_str(&t)?;
                if v["type"] == "auth_state" {
                    return Ok((socket, v["logged_in"] == true));
                }
                bail!("unexpected greeting");
            }
        }
        bail!("closed")
    };
    tokio::time::timeout(Duration::from_secs(3), greet).await?
}

pub enum Order {
    Load { uri: String, at: u32, duration: u32 },
    Play(bool),
    Seek(u32),
    Volume(f32),
    Stop,
    Quit,
}

pub struct Player {
    pub paired_at_start: bool,
    /// Days until this build stops working, in its own words.
    pub expires_in: Option<i64>,
    orders: mpsc::UnboundedSender<Order>,
    task: tokio::task::JoinHandle<()>,
}

impl Player {
    pub fn send(&self, o: Order) {
        let _ = self.orders.send(o);
    }

    pub fn alive(&self) -> bool {
        !self.task.is_finished()
    }

    pub async fn quit(self) {
        self.send(Order::Quit);
        let _ = tokio::time::timeout(Duration::from_secs(4), self.task).await;
    }
}

/// Starts Soloist and waits until it can be controlled. Whether it is paired comes as a message.
pub async fn start(
    setup: &Setup,
    paths: &Paths,
    settings: &Settings,
    volume: f32,
    say: impl Fn(Sound) + Send + Sync + 'static,
) -> Result<Player, StartError> {
    let other = StartError::Other;
    let program = setup.program.as_ref().ok_or_else(|| other(anyhow!("Soloist ist nicht installiert")))?;
    let data = paths.soloist_data();
    std::fs::create_dir_all(&data).map_err(|e| other(e.into()))?;

    let mut process = Process { child: None, data: data.clone(), log: Log::default() };
    let (socket, logged_in) = match dial(&data).await {
        Ok(ready) => ready,
        Err(_) => {
            let _ = std::fs::remove_file(data.join("ws.port"));
            let cache = settings.audio_cache_mb.max(100).to_string();
            let mut child = Command::new(program)
                .args(["--device-name", "Groove", "--ws", "127.0.0.1:0", "--cache-size", &cache])
                .args(["--initial-volume", &percent(volume).to_string()])
                .args(["--volume-normalization", if settings.normalise { "auto" } else { "off" }])
                .arg("--data-dir")
                .arg(&data)
                .arg("--cache-dir")
                .arg(paths.cache.join("soloist"))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| other(anyhow!(e).context("Soloist lässt sich nicht starten")))?;
            if let Some(o) = child.stdout.take() {
                follow(o, process.log.clone());
            }
            if let Some(e) = child.stderr.take() {
                follow(e, process.log.clone());
            }
            process.child = Some(child);
            let since = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Ok(ready) = dial(&data).await {
                    break ready;
                }
                let gone = process.child.as_mut().and_then(|c| c.try_wait().ok().flatten());
                if let Some(status) = gone {
                    if status.code() == Some(EXPIRED) {
                        return Err(StartError::Expired);
                    }
                    // Let the last lines of output arrive.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    return Err(other(anyhow!("Soloist hat sich beendet: {}", process.last_words())));
                }
                if since.elapsed() > Duration::from_secs(20) {
                    let why = process.last_words();
                    process.stop().await;
                    return Err(other(anyhow!("Soloist antwortet nicht: {why}")));
                }
            }
        }
    };
    let expires_in = process.log.lock().unwrap_or_else(|e| e.into_inner()).iter().find_map(|l| expiry(l));
    let (orders, rx) = mpsc::unbounded_channel();
    say(Sound::Ready(logged_in));
    let driver = Driver {
        socket,
        say: Box::new(say),
        want: None,
        last_uri: String::new(),
        logged_in,
        active: false,
        base: 0,
        since: None,
    };
    let task = tokio::spawn(driver.run(rx, process));
    Ok(Player { paired_at_start: logged_in, expires_in, orders, task })
}

fn percent(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 100.0).round() as u8
}

// ---- playback -------------------------------------------------------------------------------------

struct Want {
    uri: String,
    /// What Soloist calls it; Spotify may substitute another release of the same recording.
    reported: String,
    at: u32,
    duration: u32,
    confirmed: bool,
    give_up: Instant,
    poll: Instant,
    /// The same song was playing before, so old reports cannot be told apart by their URI.
    again: bool,
}

struct Driver {
    socket: Socket,
    say: Box<dyn Fn(Sound) + Send + Sync>,
    want: Option<Want>,
    last_uri: String,
    logged_in: bool,
    active: bool,
    base: u32,
    since: Option<Instant>,
}

impl Driver {
    async fn run(mut self, mut orders: mpsc::UnboundedReceiver<Order>, process: Process) {
        loop {
            let wake = self.next_deadline();
            let r = tokio::select! {
                o = orders.recv() => match o {
                    None | Some(Order::Quit) => {
                        let _ = self.command(json!({"command": "pause"})).await;
                        process.stop().await;
                        return;
                    }
                    Some(o) => self.order(o).await,
                },
                m = self.socket.next() => match m {
                    Some(Ok(Message::Text(t))) => match serde_json::from_str(&t) {
                        Ok(v) => self.event(&v).await,
                        Err(e) => { log::warn!("soloist sent no JSON: {e}"); Ok(()) }
                    },
                    Some(Ok(Message::Close(_))) | None => Err(anyhow!("closed")),
                    Some(Ok(_)) => Ok(()),
                    Some(Err(e)) => Err(e.into()),
                },
                _ = tokio::time::sleep_until(wake.into()) => self.deadline().await,
            };
            if let Err(e) = r {
                log::warn!("soloist: {e:#}");
                let mut process = process;
                let code = match &mut process.child {
                    Some(c) => {
                        tokio::time::timeout(Duration::from_secs(1), c.wait()).await.ok().and_then(|s| s.ok()?.code())
                    }
                    None => None,
                };
                let why = process.last_words();
                process.stop().await;
                (self.say)(Sound::Gone { expired: code == Some(EXPIRED), why });
                return;
            }
        }
    }

    async fn command(&mut self, mut v: Value) -> Result<()> {
        v["type"] = json!("command");
        self.socket.send(Message::text(v.to_string())).await?;
        Ok(())
    }

    fn position(&self) -> u32 {
        self.base + self.since.map_or(0, |s| s.elapsed().as_millis() as u32)
    }

    fn set_clock(&mut self, ms: u32, running: bool) {
        self.base = ms;
        self.since = running.then(Instant::now);
    }

    fn remaining(&self) -> Duration {
        let end = self.want.as_ref().map_or(0, |w| w.duration);
        Duration::from_millis(end.saturating_sub(self.position()).into())
    }

    fn next_deadline(&self) -> Instant {
        let now = Instant::now();
        match &self.want {
            Some(w) if !w.confirmed => w.poll.min(w.give_up),
            Some(w) if self.since.is_some() && w.duration > 0 => now + self.remaining().saturating_sub(HANDOVER),
            _ => now + Duration::from_secs(3600),
        }
    }

    async fn deadline(&mut self) -> Result<()> {
        let Some(w) = &mut self.want else { return Ok(()) };
        if w.confirmed {
            if self.remaining() <= HANDOVER {
                self.finish(Sound::Ended);
            }
        } else if Instant::now() >= w.give_up {
            self.finish(Sound::Unavailable);
        } else {
            w.poll = Instant::now() + Duration::from_millis(400);
            self.command(json!({"command": "get_state"})).await?;
        }
        Ok(())
    }

    fn finish(&mut self, s: Sound) {
        self.since = None;
        self.want = None;
        (self.say)(s);
    }

    async fn order(&mut self, o: Order) -> Result<()> {
        match o {
            Order::Load { uri, at, duration } => {
                (self.say)(Sound::Accepted);
                (self.say)(Sound::Loading(at));
                self.set_clock(at, false);
                if !self.active {
                    self.command(json!({"command": "activate"})).await?;
                }
                self.command(json!({"command": "play", "uri": uri})).await?;
                let now = Instant::now();
                self.want = Some(Want {
                    again: uri == self.last_uri,
                    reported: String::new(),
                    uri,
                    at,
                    duration,
                    confirmed: false,
                    give_up: now + START_LIMIT,
                    poll: now + Duration::from_millis(400),
                });
            }
            Order::Play(false) if self.want.as_ref().is_some_and(|w| !w.confirmed) => {
                self.command(json!({"command": "pause"})).await?;
                self.finish(Sound::Released { elsewhere: false });
            }
            Order::Play(true) => self.command(json!({"command": "play"})).await?,
            Order::Play(false) => self.command(json!({"command": "pause"})).await?,
            Order::Seek(ms) => {
                match &mut self.want {
                    Some(w) if !w.confirmed => w.at = ms,
                    _ => self.command(json!({"command": "seek", "position_ms": ms})).await?,
                }
                self.set_clock(ms, self.since.is_some());
                (self.say)(Sound::Position(ms));
            }
            Order::Volume(v) => self.command(json!({"command": "set_volume", "volume": percent(v)})).await?,
            Order::Stop => {
                self.want = None;
                self.since = None;
                self.command(json!({"command": "pause"})).await?;
            }
            Order::Quit => {}
        }
        Ok(())
    }

    async fn event(&mut self, v: &Value) -> Result<()> {
        match v["type"].as_str().unwrap_or_default() {
            "auth_state" => {
                let now = v["logged_in"] == true;
                self.active = v["is_active"] == true;
                if now != self.logged_in {
                    self.logged_in = now;
                    (self.say)(Sound::Ready(now));
                }
            }
            "device_changed" => {
                self.active = v["is_active"] == true;
                if !self.active && self.want.as_ref().is_some_and(|w| w.confirmed) {
                    self.finish(Sound::Released { elsewhere: true });
                }
            }
            "playback_state" => {
                if let Some(a) = v["is_active"].as_bool() {
                    self.active = a;
                }
                self.check_repeat(v).await?;
                self.snapshot(v).await?;
            }
            "options_changed" => self.check_repeat(v).await?,
            "track_changed" => {
                let uri = v["item"]["uri"].as_str().unwrap_or_default();
                if self.want.as_ref().is_some_and(|w| w.confirmed) {
                    self.now_plays(uri);
                } else if self.want.is_some() {
                    self.command(json!({"command": "get_state"})).await?;
                }
            }
            "playback_changed" if self.want.as_ref().is_some_and(|w| w.confirmed) => {
                self.status(v["status"].as_str().unwrap_or_default());
            }
            "position_sync" if self.want.as_ref().is_some_and(|w| w.confirmed) => {
                if let Some(ms) = position(v) {
                    self.set_clock(ms, self.since.is_some());
                    (self.say)(Sound::Position(ms));
                }
            }
            "command_result" if v["command"] == "play" && self.want.as_ref().is_some_and(|w| !w.confirmed) => {
                self.command(json!({"command": "get_state"})).await?;
            }
            "error" => {
                log::warn!("soloist: {}", v["message"].as_str().unwrap_or_default());
                // Errors do not say which command they belong to, so give the song a little longer.
                if let Some(w) = self.want.as_mut().filter(|w| !w.confirmed) {
                    w.give_up = w.give_up.min(Instant::now() + Duration::from_secs(4));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Groove repeats and shuffles by itself; a leftover setting would make songs start over.
    async fn check_repeat(&mut self, v: &Value) -> Result<()> {
        let repeat = v["options"]["repeat"].as_str().unwrap_or("off");
        if self.want.is_some() && repeat != "off" {
            let which = if repeat == "track" { "set_repeat_track" } else { "set_repeat_context" };
            self.command(json!({"command": which, "enabled": false})).await?;
        }
        Ok(())
    }

    async fn snapshot(&mut self, v: &Value) -> Result<()> {
        let uri = v["item"]["uri"].as_str().unwrap_or_default().to_owned();
        let status = v["status"].as_str().unwrap_or_default().to_owned();
        let at = position(v);
        let Some(w) = &mut self.want else {
            self.last_uri = uri;
            return Ok(());
        };
        if w.confirmed {
            if self.now_plays(&uri) {
                if let Some(ms) = at {
                    self.set_clock(ms, false);
                }
                self.status(&status);
            }
            return Ok(());
        }
        // Still the previous song?
        let fresh = if w.again { at.is_none_or(|ms| ms < 5000) } else { uri != self.last_uri };
        if uri.is_empty() || !fresh || !matches!(status.as_str(), "playing" | "buffering") {
            return Ok(());
        }
        w.confirmed = true;
        w.reported = uri.clone();
        if let Some(d) = v["item"]["decorations"]["playback"]["duration_ms"].as_u64().filter(|d| *d > 0) {
            w.duration = d as u32;
        }
        let from = w.at;
        self.last_uri = uri;
        if from > 0 {
            self.command(json!({"command": "seek", "position_ms": from})).await?;
            self.set_clock(from, false);
        } else {
            self.set_clock(at.unwrap_or(0), false);
        }
        self.status(&status);
        Ok(())
    }

    /// False if the song was replaced, which also ends Groove's part.
    fn now_plays(&mut self, uri: &str) -> bool {
        let Some(w) = &mut self.want else { return false };
        if uri == w.reported || uri.is_empty() {
            return true;
        }
        self.last_uri = uri.to_owned();
        if uri == w.uri {
            // First seen under another name, or a late report about something in between.
            w.reported = uri.to_owned();
            return true;
        }
        if self.remaining() < Duration::from_secs(3) {
            self.finish(Sound::Ended);
        } else {
            self.finish(Sound::Released { elsewhere: true });
        }
        false
    }

    fn status(&mut self, status: &str) {
        let at = self.position();
        match status {
            "playing" => {
                self.set_clock(at, true);
                (self.say)(Sound::Playing(at));
            }
            "buffering" => {
                self.set_clock(at, false);
                (self.say)(Sound::Loading(at));
            }
            "paused" => {
                self.set_clock(at, false);
                (self.say)(Sound::Paused(at));
            }
            "idle" | "stopped" if self.remaining() < Duration::from_secs(3) => self.finish(Sound::Ended),
            "idle" | "stopped" => self.finish(Sound::Released { elsewhere: false }),
            _ => {}
        }
    }
}

/// The reported position, moved on by the time since it was measured.
fn position(v: &Value) -> Option<u32> {
    let p = &v["position"];
    let ms = p["position_ms"].as_f64()?;
    let age = p["timestamp_ms"].as_f64().map_or(0.0, |t| chrono::Utc::now().timestamp_millis() as f64 - t);
    let speed = p["speed"].as_f64().unwrap_or(0.0);
    // While a song runs undisturbed the measurement may be minutes old, but never a day.
    let age = if (0.0..86_400_000.0).contains(&age) { age } else { 0.0 };
    Some((ms + age * speed).max(0.0) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_build_date() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        let day = |m, d| NaiveDate::from_ymd_opt(2026, m, d);
        assert_eq!(build_date("Soloist 2.0.0.5\nbuilt 2026-12-01T10:00:00Z ä", today), day(12, 1));
        assert_eq!(build_date("spec 2011-01-01, build 2026-11-30", today), day(11, 30));
        assert_eq!(build_date("Build: Dec  1 2026 10:00:00", today), day(12, 1));
        let real = "soloist 2.1.1.8 build 1798027372 (20261223) (gf827bc67b2) (macos/aarch64)";
        assert_eq!(build_date(real, today), day(12, 23));
        assert_eq!(expiry("2026-12-23 17:28:52.923: client expires in 89 days"), Some(89));
        assert_eq!(expiry("ready, device_name=Groove"), None);
        assert_eq!(build_date("soloist 2.0", today), None);
    }

    #[test]
    fn recognises_spotifys_signature() {
        assert!(signed_by_spotify("Identifier=x\nAuthority=Developer ID Application: Spotify (ABC)\n"));
        assert!(!signed_by_spotify("Authority=Developer ID Application: Someone (Spotify)\n"));
        assert!(!signed_by_spotify("Signature=adhoc\n"));
    }

    #[test]
    fn positions_move_on_with_time() {
        let now = chrono::Utc::now().timestamp_millis();
        let at = |speed: f64| {
            position(&json!({"position": {"position_ms": 1000, "timestamp_ms": now - 500, "speed": speed}})).unwrap()
        };
        assert_eq!(at(0.0), 1000);
        assert!((1500..1600).contains(&at(1.0)));
    }
}
