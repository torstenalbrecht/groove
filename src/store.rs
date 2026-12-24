//! Local SQLite database: listening history and playlist backups. Nothing leaves this computer.

use crate::files::{Entry, Scan, Stamp};
use crate::model::Track;
use anyhow::Result;
use chrono::{Datelike, Duration, Local, NaiveDate};
use rusqlite::{Connection, params};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

pub struct Store(Mutex<Connection>);

#[derive(Clone, Debug)]
pub struct Play {
    pub track: std::sync::Arc<Track>,
    pub started_at: i64,
    pub heard_ms: u64,
}

/// Like Spotify, count a play from 30 seconds on; shorter songs from half their length on.
pub fn counts(heard_ms: u64, duration_ms: u64) -> bool {
    heard_ms >= 30_000.min(duration_ms / 2).max(1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Span {
    Week,
    #[default]
    Month,
    Year,
    All,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ranked {
    pub name: String,
    pub detail: String,
    pub plays: u32,
    pub ms: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub span: Span,
    pub ms: u64,
    pub plays: u32,
    pub songs: u32,
    pub artists: u32,
    /// (label, listening time); days for week and month, months otherwise.
    pub bars: Vec<(String, u64)>,
    pub hours: [u64; 24],
    pub top_songs: Vec<Ranked>,
    pub top_artists: Vec<Ranked>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Backup {
    pub id: i64,
    pub playlist: String,
    pub reason: String,
    pub at: i64,
    pub count: u32,
}

const KEEP_BACKUPS: u32 = 10;

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    #[cfg(test)]
    pub fn memory() -> Self {
        Self::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn init(db: Connection) -> Result<Self> {
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS plays (
                 id INTEGER PRIMARY KEY,
                 started_at INTEGER NOT NULL,
                 heard_ms INTEGER NOT NULL,
                 duration_ms INTEGER NOT NULL,
                 counted INTEGER NOT NULL,
                 uri TEXT NOT NULL,
                 name TEXT NOT NULL,
                 artists TEXT NOT NULL,
                 album TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS plays_started ON plays (started_at);
             CREATE TABLE IF NOT EXISTS backups (
                 id INTEGER PRIMARY KEY,
                 playlist_id TEXT NOT NULL,
                 name TEXT NOT NULL,
                 reason TEXT NOT NULL,
                 at INTEGER NOT NULL,
                 uris TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS cache (key TEXT PRIMARY KEY, at INTEGER NOT NULL, json TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS files (
                 path TEXT PRIMARY KEY,
                 modified INTEGER NOT NULL,
                 size INTEGER NOT NULL,
                 json TEXT NOT NULL
             );",
        )?;
        Ok(Store(Mutex::new(db)))
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add_play(&self, p: &Play) -> Result<()> {
        let names: Vec<&str> = p.track.artists.iter().map(|a| a.name.as_str()).collect();
        self.db().execute(
            "INSERT INTO plays (started_at, heard_ms, duration_ms, counted, uri, name, artists, album)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                p.started_at,
                p.heard_ms as i64,
                p.track.duration_ms,
                counts(p.heard_ms, p.track.duration_ms.into()),
                p.track.uri,
                p.track.name,
                serde_json::to_string(&names)?,
                p.track.album.name,
            ],
        )?;
        Ok(())
    }

    pub fn clear_plays(&self) -> Result<()> {
        self.db().execute_batch("DELETE FROM plays; VACUUM;")?;
        Ok(())
    }

    pub fn stats(&self, span: Span) -> Result<Stats> {
        self.stats_at(span, Local::now().date_naive())
    }

    fn stats_at(&self, span: Span, today: NaiveDate) -> Result<Stats> {
        let db = self.db();
        let first: Option<String> =
            db.query_row("SELECT min(date(started_at, 'unixepoch', 'localtime')) FROM plays", [], |r| r.get(0))?;
        let from = match span {
            Span::Week => today - Duration::days(6),
            Span::Month => today - Duration::days(29),
            Span::Year => month_back(today, 11),
            Span::All => first.and_then(|f| f.parse().ok()).unwrap_or(today),
        };
        let since = from.format("%Y-%m-%d").to_string();
        const RANGE: &str = "date(started_at, 'unixepoch', 'localtime') >= ?1";

        let mut s = Stats { span, ..Default::default() };
        (s.ms, s.plays, s.songs) = db.query_row(
            &format!(
                "SELECT coalesce(sum(heard_ms), 0), coalesce(sum(counted), 0),
                        count(DISTINCT CASE WHEN counted THEN uri END) FROM plays WHERE {RANGE}"
            ),
            [&since],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?, r.get(2)?)),
        )?;
        s.artists = db.query_row(
            &format!("SELECT count(DISTINCT a.value) FROM plays, json_each(artists) a WHERE counted AND {RANGE}"),
            [&since],
            |r| r.get(0),
        )?;

        let daily = matches!(span, Span::Week | Span::Month);
        let key = if daily { "%Y-%m-%d" } else { "%Y-%m" };
        let mut q = db.prepare(&format!(
            "SELECT strftime('{key}', started_at, 'unixepoch', 'localtime'), sum(heard_ms)
             FROM plays WHERE {RANGE} GROUP BY 1"
        ))?;
        let found = q
            .query_map([&since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)))?
            .collect::<Result<std::collections::HashMap<_, _>, _>>()?;
        let mut d = if daily { from } else { from.with_day(1).unwrap_or(from) };
        while d <= today {
            let label = if daily { d.format("%d.%m.") } else { d.format("%m/%y") }.to_string();
            s.bars.push((label, found.get(&d.format(key).to_string()).copied().unwrap_or(0)));
            d = if daily { d + Duration::days(1) } else { month_back(d, -1) };
        }

        let mut q = db.prepare(&format!(
            "SELECT CAST(strftime('%H', started_at, 'unixepoch', 'localtime') AS INTEGER), sum(heard_ms)
             FROM plays WHERE {RANGE} GROUP BY 1"
        ))?;
        for row in q.query_map([&since], |r| Ok((r.get::<_, usize>(0)?, r.get::<_, i64>(1)?)))? {
            let (h, ms) = row?;
            s.hours[h % 24] = ms as u64;
        }

        let ranked = |sql: &str| -> Result<Vec<Ranked>> {
            let mut q = db.prepare(sql)?;
            let rows = q.query_map([&since], |r| {
                Ok(Ranked { name: r.get(0)?, detail: r.get(1)?, plays: r.get(2)?, ms: r.get::<_, i64>(3)? as u64 })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        };
        s.top_songs = ranked(&format!(
            "SELECT name, coalesce((SELECT group_concat(value, ', ') FROM json_each(artists)), ''), sum(counted) n, sum(heard_ms) ms
             FROM plays WHERE {RANGE} GROUP BY uri HAVING n > 0 ORDER BY n DESC, ms DESC LIMIT 25"
        ))?;
        s.top_artists = ranked(&format!(
            "SELECT a.value, '', sum(counted) n, sum(heard_ms) ms
             FROM plays, json_each(artists) a WHERE {RANGE}
             GROUP BY a.value HAVING n > 0 ORDER BY n DESC, ms DESC LIMIT 25"
        ))?;
        Ok(s)
    }

    pub fn plays_csv(&self) -> Result<String> {
        let db = self.db();
        let mut out = String::from("gestartet,gehoert_s,laenge_s,gezaehlt,titel,kuenstler,album,uri\n");
        let mut q = db.prepare(
            "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', started_at, 'unixepoch'), heard_ms, duration_ms, counted, name,
                    (SELECT group_concat(value, '; ') FROM json_each(artists)), album, uri
             FROM plays ORDER BY started_at",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let line = [
                r.get::<_, String>(0)?,
                format!("{:.1}", r.get::<_, i64>(1)? as f64 / 1000.0),
                format!("{:.1}", r.get::<_, i64>(2)? as f64 / 1000.0),
                r.get::<_, i64>(3)?.to_string(),
                r.get(4)?,
                r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                r.get(6)?,
                r.get(7)?,
            ];
            csv_line(&mut out, &line);
        }
        Ok(out)
    }

    // ---- copies of the Spotify library --------------------------------------------------------

    /// The stored copy and when it was made (Unix seconds).
    pub fn cached<T: DeserializeOwned>(&self, key: &str) -> Option<(T, i64)> {
        let row = self
            .db()
            .query_row("SELECT json, at FROM cache WHERE key = ?1", [key], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)));
        let (json, at) = row.ok()?;
        Some((serde_json::from_str(&json).ok()?, at))
    }

    pub fn remember<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.db().execute(
            "INSERT OR REPLACE INTO cache (key, at, json) VALUES (?1, ?2, ?3)",
            params![key, chrono::Utc::now().timestamp(), serde_json::to_string(value)?],
        )?;
        Ok(())
    }

    pub fn cache_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let db = self.db();
        let mut q = db.prepare("SELECT key FROM cache WHERE substr(key, 1, length(?1)) = ?1")?;
        Ok(q.query_map([prefix], |r| r.get(0))?.collect::<Result<_, _>>()?)
    }

    pub fn forget(&self, key: &str) -> Result<()> {
        self.db().execute("DELETE FROM cache WHERE key = ?1", [key])?;
        Ok(())
    }

    pub fn clear_cache(&self) -> Result<()> {
        self.db().execute("DELETE FROM cache", [])?;
        Ok(())
    }

    // ---- own music ----------------------------------------------------------------------------

    pub fn file_stamps(&self) -> Result<HashMap<String, Stamp>> {
        let db = self.db();
        let mut q = db.prepare("SELECT path, modified, size FROM files")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, Stamp { modified: r.get(1)?, size: r.get(2)? })))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn apply_scan(&self, scan: &Scan) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        for path in &scan.gone {
            tx.execute("DELETE FROM files WHERE path = ?1", [path])?;
        }
        for (path, stamp, entry) in &scan.changed {
            tx.execute(
                "INSERT OR REPLACE INTO files (path, modified, size, json) VALUES (?1, ?2, ?3, ?4)",
                params![path, stamp.modified, stamp.size, serde_json::to_string(entry)?],
            )?;
        }
        Ok(tx.commit()?)
    }

    /// By artist, album, disc and track number.
    pub fn files(&self) -> Result<Vec<Track>> {
        let db = self.db();
        let mut q = db.prepare("SELECT json FROM files")?;
        let mut all = Vec::new();
        for json in q.query_map([], |r| r.get::<_, String>(0))? {
            if let Ok(e) = serde_json::from_str::<Entry>(&json?) {
                all.push(e);
            }
        }
        all.sort_by_cached_key(|e| {
            let (artist, album) = (e.artist.to_lowercase(), e.track.album.name.to_lowercase());
            (artist, album, e.disc, e.number, e.track.name.to_lowercase())
        });
        Ok(all.into_iter().map(|e| e.track).collect())
    }

    pub fn add_backup(&self, playlist_id: &str, name: &str, reason: &str, uris: &[String]) -> Result<()> {
        let db = self.db();
        db.execute(
            "INSERT INTO backups (playlist_id, name, reason, at, uris) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![playlist_id, name, reason, chrono::Utc::now().timestamp(), serde_json::to_string(uris)?],
        )?;
        db.execute(
            "DELETE FROM backups WHERE playlist_id = ?1 AND id NOT IN
                 (SELECT id FROM backups WHERE playlist_id = ?1 ORDER BY id DESC LIMIT ?2)",
            params![playlist_id, KEEP_BACKUPS],
        )?;
        Ok(())
    }

    pub fn backups(&self) -> Result<Vec<Backup>> {
        let db = self.db();
        let mut q = db.prepare("SELECT id, name, reason, at, json_array_length(uris) FROM backups ORDER BY id DESC")?;
        let rows = q.query_map([], |r| {
            Ok(Backup { id: r.get(0)?, playlist: r.get(1)?, reason: r.get(2)?, at: r.get(3)?, count: r.get(4)? })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn backup_uris(&self, id: i64) -> Result<(String, i64, Vec<String>)> {
        let (name, at, raw): (String, i64, String) =
            self.db().query_row("SELECT name, at, uris FROM backups WHERE id = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        Ok((name, at, serde_json::from_str(&raw)?))
    }
}

fn month_back(d: NaiveDate, n: i32) -> NaiveDate {
    let m = d.year() * 12 + d.month0() as i32 - n;
    NaiveDate::from_ymd_opt(m.div_euclid(12), m.rem_euclid(12) as u32 + 1, 1).unwrap_or(d)
}

pub fn csv_line(out: &mut String, cells: &[String]) {
    for (i, c) in cells.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        if c.contains([',', '"', '\n', '\r']) {
            out.push('"');
            out.push_str(&c.replace('"', "\"\""));
            out.push('"');
        } else {
            out.push_str(c);
        }
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Named;
    use chrono::TimeZone;
    use std::sync::Arc;

    fn play(name: &str, artists: &[&str], day: u32, hour: u32, heard_ms: u64) -> Play {
        let at = Local.with_ymd_and_hms(2026, 12, day, hour, 0, 0).unwrap().timestamp();
        Play {
            track: Arc::new(Track {
                uri: format!("spotify:track:{name}"),
                name: name.into(),
                artists: artists.iter().map(|a| Named { id: String::new(), name: a.to_string() }).collect(),
                duration_ms: 200_000,
                ..Default::default()
            }),
            started_at: at,
            heard_ms,
        }
    }

    #[test]
    fn statistics_add_up() {
        let s = Store::memory();
        let today = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        s.add_play(&play("A", &["X", "Y"], 23, 9, 200_000)).unwrap();
        s.add_play(&play("A", &["X", "Y"], 22, 9, 100_000)).unwrap();
        s.add_play(&play("B", &["X"], 22, 21, 10_000)).unwrap(); // skipped
        s.add_play(&play("C", &["Z"], 1, 21, 50_000)).unwrap(); // outside the week

        let w = s.stats_at(Span::Week, today).unwrap();
        assert_eq!((w.ms, w.plays, w.songs, w.artists), (310_000, 2, 1, 2));
        assert_eq!(w.bars.len(), 7);
        assert_eq!(w.bars[6], ("23.12.".into(), 200_000));
        assert_eq!(w.bars[5].1, 110_000);
        assert_eq!((w.hours[9], w.hours[21]), (300_000, 10_000));
        assert_eq!(w.top_songs[0].detail, "X, Y");
        assert_eq!(w.top_artists.len(), 2);

        assert_eq!(s.stats_at(Span::Month, today).unwrap().plays, 3);
        let y = s.stats_at(Span::Year, today).unwrap();
        assert_eq!((y.bars.len(), y.bars[0].0.as_str(), y.bars[11].0.as_str()), (12, "01/26", "12/26"));
        assert_eq!(s.stats_at(Span::All, today).unwrap().bars.len(), 1);
    }

    #[test]
    fn empty_history_is_fine() {
        assert_eq!(Store::memory().stats(Span::All).unwrap().plays, 0);
    }

    #[test]
    fn keeps_the_last_ten_backups_per_playlist() {
        let s = Store::memory();
        for i in 0..12 {
            s.add_backup("p", &format!("n{i}"), "Test", &["a".into(), "b".into()]).unwrap();
        }
        let b = s.backups().unwrap();
        assert_eq!((b.len(), b[0].playlist.as_str(), b[0].count), (10, "n11", 2));
        assert_eq!(s.backup_uris(b[0].id).unwrap().2, ["a", "b"]);
    }

    #[test]
    fn csv_is_quoted() {
        let mut o = String::new();
        csv_line(&mut o, &["a,b".into(), "say \"hi\"".into(), "c".into()]);
        assert_eq!(o, "\"a,b\",\"say \"\"hi\"\"\",c\n");
    }
}
