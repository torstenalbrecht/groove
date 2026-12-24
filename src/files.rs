//! Music files on this computer: finding them, reading their tags and playing them.
//! Nothing in here talks to the network.

use crate::engine::Sound;
use crate::model::{Kind, Named, Track};
use crate::soloist::Order;
use anyhow::{Context, Result, anyhow};
use lofty::file::{AudioFile, TaggedFile, TaggedFileExt};
use lofty::picture::PictureType;
use lofty::tag::{Accessor, ItemKey, Tag};
use rodio::Source;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const TYPES: [&str; 11] = ["mp3", "flac", "m4a", "m4b", "aac", "ogg", "oga", "wav", "wave", "aif", "aiff"];

/// One file as stored in the database.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub track: Track,
    /// Sorts compilations together: the album artist if there is one.
    pub artist: String,
    pub disc: u32,
    pub number: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub modified: i64,
    pub size: i64,
}

#[derive(Default)]
pub struct Scan {
    pub changed: Vec<(String, Stamp, Entry)>,
    pub gone: Vec<String>,
}

pub fn path_of(uri: &str) -> Option<PathBuf> {
    url::Url::parse(uri).ok().filter(|u| u.scheme() == "file")?.to_file_path().ok()
}

fn is_music(path: &Path) -> bool {
    let hidden = path.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    !hidden && TYPES.contains(&ext.as_str())
}

fn collect(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        log::warn!("{} is not readable", dir.display());
        return;
    };
    for e in entries.flatten() {
        let (path, Ok(kind)) = (e.path(), e.file_type()) else { continue };
        // Links are not followed, so there are no circles.
        if kind.is_dir() && depth > 0 && !e.file_name().to_string_lossy().starts_with('.') {
            collect(&path, depth - 1, out);
        } else if kind.is_file() && is_music(&path) {
            out.push(path);
        }
    }
}

/// Compares the folders with what is `known` and reads the tags of new and changed files only.
pub fn scan(folders: &[PathBuf], known: &HashMap<String, Stamp>, mut progress: impl FnMut(usize, usize)) -> Scan {
    let mut found = Vec::new();
    // An unplugged drive must not empty the collection.
    let absent: Vec<&PathBuf> = folders.iter().filter(|f| !f.is_dir()).collect();
    folders.iter().filter(|f| f.is_dir()).for_each(|f| collect(f, 24, &mut found));
    let mut out = Scan::default();
    let mut seen = HashSet::new();
    let total = found.len();
    for (n, path) in found.into_iter().enumerate() {
        progress(n, total);
        let Some(key) = path.to_str().map(str::to_owned) else { continue };
        let Ok(meta) = path.metadata() else { continue };
        let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        let stamp = Stamp { modified: modified.map_or(0, |d| d.as_secs() as i64), size: meta.len() as i64 };
        if !seen.insert(key.clone()) || known.get(&key) == Some(&stamp) {
            continue;
        }
        match read(&path, stamp.modified) {
            Ok(e) => out.changed.push((key, stamp, e)),
            Err(e) => {
                log::warn!("{}: {e:#}", path.display());
                seen.remove(&key);
            }
        }
    }
    out.gone = known
        .keys()
        .filter(|k| !seen.contains(*k) && !absent.iter().any(|a| Path::new(k).starts_with(a)))
        .cloned()
        .collect();
    out
}

fn best_tag(file: &TaggedFile) -> Option<&Tag> {
    file.primary_tag().or_else(|| file.first_tag())
}

fn read(path: &Path, modified: i64) -> Result<Entry> {
    let file = lofty::read_from_path(path)?;
    let tag = best_tag(&file);
    let text =
        |key: ItemKey| tag.and_then(|t| t.get_string(key)).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let artist = text(ItemKey::TrackArtist).or_else(|| text(ItemKey::AlbumArtist)).unwrap_or_default();
    let named = |name: String| Named { id: String::new(), name };
    let uri = url::Url::from_file_path(path).map_err(|()| anyhow!("no absolute path"))?.to_string();
    Ok(Entry {
        artist: text(ItemKey::AlbumArtist).unwrap_or_else(|| artist.clone()),
        disc: tag.and_then(|t| t.disk()).unwrap_or(1),
        number: tag.and_then(|t| t.track()).unwrap_or(0),
        track: Track {
            name: text(ItemKey::TrackTitle).unwrap_or(stem),
            artists: if artist.is_empty() { Vec::new() } else { vec![named(artist)] },
            album: named(text(ItemKey::AlbumTitle).unwrap_or_default()),
            cover: Some(uri.clone()),
            duration_ms: file.properties().duration().as_millis() as u32,
            added_at: chrono::DateTime::from_timestamp(modified, 0).map(|d| d.to_rfc3339()),
            isrc: text(ItemKey::Isrc),
            kind: Kind::File,
            uri,
        },
    })
}

/// The embedded picture, or one that lies next to the file.
pub fn cover(path: &Path) -> Result<Vec<u8>> {
    let file = lofty::read_from_path(path)?;
    let pictures = file.tags().iter().flat_map(|t| t.pictures());
    let embedded =
        pictures.clone().find(|p| p.pic_type() == PictureType::CoverFront).or_else(|| pictures.clone().next());
    if let Some(p) = embedded {
        return Ok(p.data().to_vec());
    }
    let dir = path.parent().context("no folder")?;
    for name in ["cover", "folder", "front", "Cover", "Folder", "Front"] {
        for ext in ["jpg", "jpeg", "png"] {
            if let Ok(raw) = std::fs::read(dir.join(format!("{name}.{ext}"))) {
                return Ok(raw);
            }
        }
    }
    Err(anyhow!("no cover"))
}

/// ReplayGain aims a little lower than Spotify does, hence the offset. Never lets the peak clip.
fn gain(path: &Path) -> f32 {
    let value = |key: ItemKey| -> Option<f32> {
        let file = lofty::read_from_path(path).ok()?;
        let text = best_tag(&file)?.get_string(key)?.to_lowercase();
        text.trim().trim_end_matches("db").trim().parse().ok()
    };
    let Some(db) = value(ItemKey::ReplayGainTrackGain) else { return 1.0 };
    let peak = value(ItemKey::ReplayGainTrackPeak).filter(|p| *p > 0.0).unwrap_or(1.0);
    linear_gain(db, peak)
}

fn linear_gain(db: f32, peak: f32) -> f32 {
    10f32.powf((db.clamp(-30.0, 30.0) + 4.0) / 20.0).min(1.0 / peak)
}

// ---- playback -------------------------------------------------------------------------------------

/// Keeps the sound going for as long as it lives.
enum Speaker {
    Device {
        _sink: rodio::MixerDeviceSink,
    },
    /// Consumes the samples at normal speed without a sound card; for the demo and the tests.
    Clock(Arc<AtomicBool>),
}

impl Drop for Speaker {
    fn drop(&mut self) {
        if let Speaker::Clock(on) = self {
            on.store(false, Ordering::Relaxed);
        }
    }
}

struct Deck {
    player: rodio::Player,
    _speaker: Speaker,
}

fn open(uri: &str, at: u32, volume: f32, normalise: bool, silent: bool) -> Result<Deck> {
    let path = path_of(uri).context("no file")?;
    let source = rodio::Decoder::try_from(File::open(&path)?)?;
    let gain = if normalise { gain(&path) } else { 1.0 };
    let (player, speaker) = if silent {
        let (player, mut output) = rodio::Player::new();
        let on = Arc::new(AtomicBool::new(true));
        let speaker = Speaker::Clock(on.clone());
        std::thread::spawn(move || {
            let begin = Instant::now();
            let mut taken = 0.0;
            while on.load(Ordering::Relaxed) {
                while taken < begin.elapsed().as_secs_f64() {
                    let per_second = f64::from(output.sample_rate().get()) * f64::from(output.channels().get());
                    if output.next().is_none() {
                        return;
                    }
                    taken += 1.0 / per_second;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        (player, speaker)
    } else {
        // Opened for every song, so that playback follows a change of headphones.
        let mut sink = rodio::DeviceSinkBuilder::open_default_sink().context("Kein Ausgabegerät")?;
        sink.log_on_drop(false);
        (rodio::Player::connect_new(sink.mixer()), Speaker::Device { _sink: sink })
    };
    player.set_volume(loudness(volume));
    player.append(source.amplify(gain));
    if at > 0 {
        player.try_seek(Duration::from_millis(at.into())).map_err(|e| anyhow!("seek: {e}"))?;
    }
    Ok(Deck { player, _speaker: speaker })
}

/// The ear hears loudness roughly logarithmically; a square comes close enough for a slider.
fn loudness(v: f32) -> f32 {
    v.clamp(0.0, 1.0).powi(2)
}

/// Plays files on a thread of its own; understands the same orders as Soloist.
pub struct FilePlayer {
    orders: mpsc::Sender<Order>,
    normalise: Arc<AtomicBool>,
}

impl FilePlayer {
    pub fn start(volume: f32, normalise: bool, silent: bool, say: impl Fn(Sound) + Send + 'static) -> Self {
        let (orders, rx) = mpsc::channel();
        let normalise = Arc::new(AtomicBool::new(normalise));
        let level = normalise.clone();
        std::thread::spawn(move || run(rx, volume, &level, silent, say));
        FilePlayer { orders, normalise }
    }

    pub fn send(&self, o: Order) {
        let _ = self.orders.send(o);
    }

    /// Takes effect with the next song.
    pub fn set_normalise(&self, on: bool) {
        self.normalise.store(on, Ordering::Relaxed);
    }
}

fn run(rx: mpsc::Receiver<Order>, mut volume: f32, normalise: &AtomicBool, silent: bool, say: impl Fn(Sound)) {
    let mut deck: Option<Deck> = None;
    let mut told = Instant::now();
    let now = |d: &Deck| d.player.get_pos().as_millis() as u32;
    loop {
        let playing = deck.as_ref().is_some_and(|d| !d.player.is_paused());
        let wait = if playing { Duration::from_millis(40) } else { Duration::from_secs(3600) };
        match rx.recv_timeout(wait) {
            Ok(Order::Load { uri, at, .. }) => {
                // Release the device before it is opened again.
                drop(deck.take());
                say(Sound::Accepted);
                say(Sound::Loading(at));
                match open(&uri, at, volume, normalise.load(Ordering::Relaxed), silent) {
                    Ok(d) => {
                        say(Sound::Playing(at));
                        told = Instant::now();
                        deck = Some(d);
                    }
                    Err(e) => {
                        log::error!("{uri}: {e:#}");
                        say(Sound::Unavailable);
                    }
                }
            }
            Ok(Order::Play(on)) => {
                if let Some(d) = &deck {
                    if on {
                        d.player.play();
                        say(Sound::Playing(now(d)));
                    } else {
                        d.player.pause();
                        say(Sound::Paused(now(d)));
                    }
                }
            }
            Ok(Order::Seek(ms)) => {
                if let Some(d) = &deck {
                    if let Err(e) = d.player.try_seek(Duration::from_millis(ms.into())) {
                        log::warn!("seek: {e}");
                    }
                    say(Sound::Position(now(d)));
                }
            }
            Ok(Order::Volume(v)) => {
                volume = v;
                if let Some(d) = &deck {
                    d.player.set_volume(loudness(v));
                }
            }
            Ok(Order::Stop) => deck = None,
            Ok(Order::Quit) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if let Some(d) = &deck {
            if d.player.empty() {
                deck = None;
                say(Sound::Ended);
            } else if !d.player.is_paused() && told.elapsed() > Duration::from_secs(5) {
                told = Instant::now();
                say(Sound::Position(now(d)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::make_song;

    #[test]
    fn reads_tags_and_notices_changes() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("Álbum & mehr #1");
        make_song(&sub, 2, "Zweites Stück", "Die Probe", "Heft 1", 1.0).unwrap();
        let first = make_song(&sub, 1, "Erstes Stück", "Die Probe", "Heft 1", 1.5).unwrap();
        std::fs::write(sub.join("notizen.txt"), "x").unwrap();
        std::fs::write(sub.join("kaputt.mp3"), "x").unwrap();
        std::fs::write(sub.join("._geist.mp3"), "x").unwrap();

        let folders = [dir.path().to_owned()];
        let s = scan(&folders, &HashMap::new(), |_, _| {});
        assert_eq!(s.changed.len(), 2);
        let (key, _, e) = s.changed.iter().find(|c| c.2.number == 1).unwrap();
        assert_eq!((e.track.name.as_str(), e.track.artist_line().as_str()), ("Erstes Stück", "Die Probe"));
        assert_eq!((e.track.album.name.as_str(), e.track.duration_ms), ("Heft 1", 1500));
        assert_eq!(path_of(&e.track.uri).as_deref(), Some(first.as_path()));
        assert_eq!(Path::new(key), first);

        let known: HashMap<_, _> = s.changed.iter().map(|c| (c.0.clone(), c.1)).collect();
        let again = scan(&folders, &known, |_, _| {});
        assert!(again.changed.is_empty() && again.gone.is_empty());
        std::fs::remove_file(&first).unwrap();
        assert_eq!(scan(&folders, &known, |_, _| {}).gone, std::slice::from_ref(key));
        // The whole folder is missing, as with an unplugged drive: keep everything.
        std::fs::remove_dir_all(dir.path()).unwrap();
        assert!(scan(&folders, &known, |_, _| {}).gone.is_empty());
        // The folder was taken out of the settings: drop everything.
        assert_eq!(scan(&[], &known, |_, _| {}).gone.len(), 2);
    }

    #[test]
    fn gain_never_clips() {
        assert!((linear_gain(-4.0, 0.9) - 1.0).abs() < 1e-6);
        assert!((linear_gain(10.0, 0.5) - 2.0).abs() < 1e-6);
        assert!(linear_gain(-10.0, 1.0) < 0.51);
    }

    #[test]
    fn pauses_seeks_and_ends() {
        let dir = tempfile::tempdir().unwrap();
        let song = make_song(dir.path(), 1, "A", "B", "C", 3.0).unwrap();
        let (tx, rx) = mpsc::channel();
        let p = FilePlayer::start(0.5, true, true, move |s| drop(tx.send(s)));
        let uri = url::Url::from_file_path(song).unwrap().to_string();
        let next = |rx: &mpsc::Receiver<Sound>| rx.recv_timeout(Duration::from_secs(4)).expect("in time");
        p.send(Order::Load { uri, at: 500, duration: 3000 });
        assert!(matches!(next(&rx), Sound::Accepted));
        assert!(matches!(next(&rx), Sound::Loading(500)));
        assert!(matches!(next(&rx), Sound::Playing(500)));
        std::thread::sleep(Duration::from_millis(300));
        p.send(Order::Play(false));
        let Sound::Paused(at) = next(&rx) else { panic!() };
        assert!((700..1000).contains(&at), "{at}");
        p.send(Order::Seek(2500));
        let Sound::Position(at) = next(&rx) else { panic!() };
        assert!((2450..2600).contains(&at), "{at}");
        p.send(Order::Play(true));
        assert!(matches!(next(&rx), Sound::Playing(_)));
        let begin = Instant::now();
        assert!(matches!(next(&rx), Sound::Ended));
        assert!((300..900).contains(&begin.elapsed().as_millis()), "{:?}", begin.elapsed());
        p.send(Order::Load { uri: "file:///gibt/es/nicht.mp3".into(), at: 0, duration: 1 });
        next(&rx);
        next(&rx);
        assert!(matches!(next(&rx), Sound::Unavailable));
    }
}
#[cfg(test)]
mod formats {
    use super::*;
    /// `GROOVE_SAMPLES=/folder cargo test formats -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a folder with samples of three seconds"]
    fn plays_and_seeks_in_every_sample() {
        let dir = PathBuf::from(std::env::var("GROOVE_SAMPLES").unwrap());
        let mut bad = 0;
        for f in std::fs::read_dir(dir).unwrap().flatten().map(|f| f.path()) {
            let name = f.file_name().unwrap().to_string_lossy().into_owned();
            let r = read(&f, 0).and_then(|e| {
                let mut d = rodio::Decoder::try_from(File::open(&f)?)?;
                let per_second = d.sample_rate().get() as f32 * d.channels().get() as f32;
                d.try_seek(Duration::from_secs(1)).map_err(|e| anyhow!("seek {e}"))?;
                Ok((e.track.name, e.track.duration_ms, d.count() as f32 / per_second))
            });
            bad +=
                usize::from(!matches!(&r, Ok((_, ms, rest)) if ms.abs_diff(3000) < 200 && (1.8..2.2).contains(rest)));
            println!("{name}: {r:?}");
        }
        assert_eq!(bad, 0);
    }
}
