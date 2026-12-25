//! Reads the history that Spotify hands out on request ("Download your data"), and that of
//! your_spotify as written by `tools/your_spotify.js`.
//!
//! The files also contain IP addresses, countries and devices. None of that is taken over.

use crate::store::{Foreign, Origin};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime};
use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Entry of `Streaming_History_Audio_*.json`; `ts` is the end of the playback.
#[derive(Deserialize)]
struct Extended {
    ts: String,
    ms_played: i64,
    master_metadata_track_name: Option<String>,
    master_metadata_album_artist_name: Option<String>,
    master_metadata_album_album_name: Option<String>,
    spotify_track_uri: Option<String>,
}

/// Entry of `StreamingHistory*.json`; `endTime` is UTC, to the minute.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    end_time: String,
    artist_name: String,
    track_name: String,
    ms_played: i64,
}

/// A line from `tools/your_spotify.js`; `played_at` is what Spotify calls it, the end.
#[derive(Deserialize)]
struct YourSpotify {
    played_at: String,
    duration_ms: u32,
    id: String,
    name: Option<String>,
    artists: Vec<String>,
    album: String,
}

#[derive(Default)]
pub struct Found {
    pub extended: Vec<Foreign>,
    pub account: Vec<Foreign>,
    /// From your_spotify, which only knows the full length of a song.
    pub yours: Vec<Foreign>,
    /// Podcasts, audiobooks and videos.
    pub skipped: usize,
}

impl Found {
    pub fn parts(self) -> [(Origin, Vec<Foreign>); 3] {
        [(Origin::Extended, self.extended), (Origin::Account, self.account), (Origin::Recent, self.yours)]
    }
}

/// Files, archives and folders may be mixed.
pub fn read(paths: &[PathBuf]) -> Result<Found> {
    let mut found = Found::default();
    for p in paths {
        visit(p, 4, &mut found).with_context(|| p.display().to_string())?;
    }
    if found.extended.is_empty() && found.account.is_empty() && found.yours.is_empty() {
        bail!(
            "Darin steckt kein Hörverlauf. Gesucht sind Dateien wie „Streaming_History_Audio_….json“ \
             oder „StreamingHistory_music_0.json“, gern auch das ganze ZIP von Spotify"
        );
    }
    Ok(found)
}

fn visit(path: &Path, depth: u32, found: &mut Found) -> Result<()> {
    if path.is_dir() {
        for e in std::fs::read_dir(path)?.flatten().filter(|_| depth > 0) {
            visit(&e.path(), depth - 1, found)?;
        }
        return Ok(());
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if name.to_lowercase().ends_with(".zip") {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?).context("Das ZIP ist beschädigt")?;
        for i in 0..zip.len() {
            let mut f = zip.by_index(i)?;
            let name = f.name()?.rsplit('/').next().unwrap_or_default().to_owned();
            if relevant(&name) && !lines(&name) {
                let mut raw = Vec::new();
                f.read_to_end(&mut raw)?;
                parse(&raw, found).with_context(|| name.clone())?;
            }
        }
    } else if lines(&name) {
        parse_lines(&std::fs::read_to_string(path)?, found)?;
    } else if relevant(&name) {
        parse(&std::fs::read(path)?, found)?;
    }
    Ok(())
}

fn lines(name: &str) -> bool {
    name.to_lowercase().ends_with(".jsonl")
}

fn parse_lines(text: &str, found: &mut Found) -> Result<()> {
    // The database shell may add lines of its own.
    for line in text.lines().filter(|l| l.starts_with('{')) {
        let r: YourSpotify = serde_json::from_str(line).context("Das ist kein Export aus your_spotify")?;
        let Some(name) = r.name else {
            found.skipped += 1;
            continue;
        };
        let end = DateTime::parse_from_rfc3339(&r.played_at).context("Unbekanntes Datum")?;
        found.yours.push(Foreign {
            started_at: end.timestamp() - i64::from(r.duration_ms) / 1000,
            heard_ms: r.duration_ms.into(),
            duration_ms: r.duration_ms,
            uri: format!("spotify:track:{}", r.id),
            name,
            artists: r.artists,
            album: r.album,
        });
    }
    Ok(())
}

/// Podcast, audiobook and video files have names of their own.
fn relevant(name: &str) -> bool {
    let n = name.to_lowercase();
    let history = n.starts_with("streaming_history_audio") || n.starts_with("endsong") || {
        n.starts_with("streaminghistory") && !n.contains("podcast") && !n.contains("audiobook")
    };
    history && n.ends_with(".json")
}

fn parse(raw: &[u8], found: &mut Found) -> Result<()> {
    if let Ok(rows) = serde_json::from_slice::<Vec<Extended>>(raw) {
        for r in rows {
            let (Some(name), Some(artist), Ok(end)) = (
                r.master_metadata_track_name,
                r.master_metadata_album_artist_name,
                DateTime::parse_from_rfc3339(&r.ts),
            ) else {
                found.skipped += 1;
                continue;
            };
            // Anything under a second was never heard.
            if r.ms_played < 1000 {
                continue;
            }
            found.extended.push(Foreign {
                started_at: end.timestamp() - r.ms_played / 1000,
                heard_ms: r.ms_played as u64,
                duration_ms: 0,
                uri: r.spotify_track_uri.unwrap_or_default(),
                name,
                artists: vec![artist],
                album: r.master_metadata_album_album_name.unwrap_or_default(),
            });
        }
        return Ok(());
    }
    let rows: Vec<Account> = serde_json::from_slice(raw).context("Unbekanntes Format")?;
    for r in rows.into_iter().filter(|r| r.ms_played >= 1000) {
        let end = NaiveDateTime::parse_from_str(&r.end_time, "%Y-%m-%d %H:%M").context("Unbekanntes Datum")?;
        found.account.push(Foreign {
            started_at: end.and_utc().timestamp() - r.ms_played / 1000,
            heard_ms: r.ms_played as u64,
            duration_ms: 0,
            uri: String::new(),
            name: r.track_name,
            artists: vec![r.artist_name],
            album: String::new(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const EXTENDED: &str = r#"[
        {"ts":"2024-03-01T12:03:20Z","username":"x","platform":"ios","ms_played":200000,"conn_country":"DE",
         "ip_addr":"203.0.113.7","master_metadata_track_name":"Ebbe","master_metadata_album_artist_name":"Nebelkrähe",
         "master_metadata_album_album_name":"Deich","spotify_track_uri":"spotify:track:1","episode_name":null,
         "skipped":false,"offline":false,"incognito_mode":false},
        {"ts":"2024-03-01T13:00:00Z","ms_played":900000,"master_metadata_track_name":null,
         "master_metadata_album_artist_name":null,"master_metadata_album_album_name":null,"spotify_track_uri":null,
         "episode_name":"Folge 1"},
        {"ts":"2024-03-01T14:00:00Z","ms_played":0,"master_metadata_track_name":"Kurz",
         "master_metadata_album_artist_name":"X","master_metadata_album_album_name":"Y","spotify_track_uri":"spotify:track:2"}
    ]"#;
    const ACCOUNT: &str =
        r#"[{"endTime":"2024-03-01 12:03","artistName":"Nebelkrähe","trackName":"Ebbe","msPlayed":180000}]"#;

    #[test]
    fn reads_both_formats_from_a_zip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("my_spotify_data.zip");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for (name, text) in [
            ("Spotify Extended Streaming History/Streaming_History_Audio_2024_1.json", EXTENDED),
            ("Spotify Account Data/StreamingHistory_music_0.json", ACCOUNT),
            ("Spotify Account Data/StreamingHistory_podcast_0.json", "[{\"podcastName\":\"P\"}]"),
            ("Spotify Account Data/Userdata.json", "{}"),
        ] {
            z.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(text.as_bytes()).unwrap();
        }
        z.finish().unwrap();
        let f = read(&[path]).unwrap();
        assert_eq!((f.extended.len(), f.account.len(), f.skipped), (1, 1, 1));
        let noon = DateTime::parse_from_rfc3339("2024-03-01T12:00:00Z").unwrap().timestamp();
        assert_eq!((f.extended[0].started_at, f.account[0].started_at), (noon, noon));
        assert_eq!((f.extended[0].album.as_str(), f.extended[0].uri.as_str()), ("Deich", "spotify:track:1"));
    }

    #[test]
    fn reads_the_export_of_your_spotify() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("your_spotify.jsonl");
        let text = r#"
{"played_at":"2024-03-01T12:03:20.512Z","duration_ms":200000,"id":"1","name":"Ebbe","artists":["Nebelkrähe","B"],"album":"Deich"}
{"played_at":"2024-03-01T13:00:00.000Z","duration_ms":0,"id":"2","name":null,"artists":[],"album":""}
"#;
        std::fs::write(&path, text).unwrap();
        let f = read(&[path]).unwrap();
        assert_eq!((f.yours.len(), f.skipped), (1, 1));
        let noon = DateTime::parse_from_rfc3339("2024-03-01T12:00:00Z").unwrap().timestamp();
        assert_eq!((f.yours[0].started_at, f.yours[0].uri.as_str()), (noon, "spotify:track:1"));
    }

    #[test]
    fn explains_what_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Userdata.json"), "{}").unwrap();
        assert!(read(&[dir.path().to_owned()]).err().unwrap().to_string().contains("kein Hörverlauf"));
        std::fs::write(dir.path().join("StreamingHistory0.json"), "[{\"a\":1}]").unwrap();
        assert!(read(&[dir.path().to_owned()]).is_err());
    }
}
