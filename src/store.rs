//! Local SQLite database: listening history, copies of the library and playlist backups. Nothing leaves this computer.

use crate::files::{Entry, Scan, Stamp};
use crate::model::Track;
use anyhow::Result;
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

/// Where an entry of the history comes from; a higher number is more precise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    /// Spotify's list of recent songs, asked for by Groove or your_spotify, without the time really heard.
    Recent = 1,
    /// "Account data": to the minute, without albums.
    Account = 2,
    /// "Extended streaming history".
    Extended = 3,
    Groove = 9,
}

/// An entry that Groove did not record itself.
#[derive(Clone, Debug, PartialEq)]
pub struct Foreign {
    pub started_at: i64,
    pub heard_ms: u64,
    /// 0 if unknown.
    pub duration_ms: u32,
    pub uri: String,
    pub name: String,
    pub artists: Vec<String>,
    pub album: String,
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
        // Databases from before 0.4 know only Groove's own entries.
        if db.prepare("SELECT origin FROM plays LIMIT 0").is_err() {
            db.execute("ALTER TABLE plays ADD COLUMN origin INTEGER NOT NULL DEFAULT 9", [])?;
        }
        Ok(Store(Mutex::new(db)))
    }

    pub(crate) fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add_play(&self, p: &Play) -> Result<()> {
        let names: Vec<&str> = p.track.artists.iter().map(|a| a.name.as_str()).collect();
        let db = self.db();
        // Spotify may already have reported the same playback, with less detail.
        db.execute(
            "DELETE FROM plays WHERE origin = ?1 AND uri = ?2 AND abs(started_at - ?3) <= 120 + ?4 / 1000",
            params![Origin::Recent as i64, p.track.uri, p.started_at, p.heard_ms as i64],
        )?;
        db.execute(
            "INSERT INTO plays (started_at, heard_ms, duration_ms, counted, uri, name, artists, album, origin)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                p.started_at,
                p.heard_ms as i64,
                p.track.duration_ms,
                counts(p.heard_ms, p.track.duration_ms.into()),
                p.track.uri,
                p.track.name,
                serde_json::to_string(&names)?,
                p.track.album.name,
                Origin::Groove as i64,
            ],
        )?;
        Ok(())
    }

    pub fn clear_plays(&self) -> Result<()> {
        self.db().execute_batch("DELETE FROM plays; VACUUM;")?;
        Ok(())
    }

    /// Adds foreign entries and returns how many were new.
    ///
    /// The same moment can be known from several sources. Groove's own entries win, then the more
    /// precise export; within the period of a better source, worse ones are left out.
    pub fn add_foreign(&self, origin: Origin, rows: &[Foreign]) -> Result<usize> {
        let (Some(from), Some(to)) = (rows.iter().map(|r| r.started_at).min(), rows.iter().map(|r| r.started_at).max())
        else {
            return Ok(0);
        };
        let key = |name: &str, artist: &str| (name.to_lowercase(), artist.to_lowercase());
        let mut db = self.db();
        let tx = db.transaction()?;
        if origin >= Origin::Account {
            tx.execute(
                "DELETE FROM plays WHERE origin < ?1 AND started_at BETWEEN ?2 AND ?3",
                params![origin as i64, from, to],
            )?;
        }
        // Songs that are already there around the same time, and periods with better data.
        type Seen = Vec<(i64, i64, bool)>;
        let mut present: HashMap<(String, String), Seen> = HashMap::new();
        let mut covered: Vec<(i64, i64)> = Vec::new();
        {
            let mut q = tx.prepare(
                "SELECT name, coalesce(json_extract(artists, '$[0]'), ''), started_at, heard_ms, origin = ?1
                 FROM plays WHERE started_at BETWEEN ?2 - 86400 AND ?3 + 86400",
            )?;
            let mut found = q.query(params![origin as i64, from, to])?;
            while let Some(r) = found.next()? {
                let k = key(&r.get::<_, String>(0)?, &r.get::<_, String>(1)?);
                present.entry(k).or_default().push((r.get(2)?, r.get(3)?, r.get(4)?));
            }
            let mut q = tx.prepare(
                "SELECT min(started_at), max(started_at) FROM plays WHERE origin > ?1 AND origin < 9 GROUP BY origin",
            )?;
            for span in q.query_map([origin as i64], |r| Ok((r.get(0)?, r.get(1)?)))? {
                covered.push(span?);
            }
        }
        let mut added = 0;
        {
            let mut insert = tx.prepare(
                "INSERT INTO plays (started_at, heard_ms, duration_ms, counted, uri, name, artists, album, origin)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for r in rows {
                if covered.iter().any(|(a, b)| (*a..=*b).contains(&r.started_at)) {
                    continue;
                }
                let k = key(&r.name, r.artists.first().map_or("", String::as_str));
                let near = present.entry(k).or_default();
                let known = near.iter().any(|&(at, heard, same)| {
                    if same {
                        // One song in a loop is several entries, so be strict.
                        at == r.started_at && heard == r.heard_ms as i64
                    } else {
                        // The other source may report the beginning or the end of the song.
                        (at - r.started_at).abs() <= 120 + (heard.max(r.heard_ms as i64)) / 1000
                    }
                });
                if known {
                    continue;
                }
                near.push((r.started_at, r.heard_ms as i64, true));
                let whole = if r.duration_ms == 0 { u64::MAX } else { r.duration_ms.into() };
                insert.execute(params![
                    r.started_at,
                    r.heard_ms as i64,
                    r.duration_ms,
                    counts(r.heard_ms, whole),
                    r.uri,
                    r.name,
                    serde_json::to_string(&r.artists)?,
                    r.album,
                    origin as i64,
                ])?;
                added += 1;
            }
        }
        tx.commit()?;
        Ok(added)
    }

    pub fn plays_csv(&self) -> Result<String> {
        let db = self.db();
        let mut out = String::from("gestartet,gehoert_s,laenge_s,gezaehlt,titel,kuenstler,album,uri,quelle\n");
        let mut q = db.prepare(
            "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', started_at, 'unixepoch'), heard_ms, duration_ms, counted, name,
                    (SELECT group_concat(value, '; ') FROM json_each(artists)), album, uri,
                    CASE origin WHEN 9 THEN 'groove' WHEN 1 THEN 'abfrage' ELSE 'import' END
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
                r.get(8)?,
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
    use std::sync::Arc;

    const DAY: i64 = 86_400;
    const T0: i64 = 1_760_000_000;

    fn row(at: i64, name: &str, heard_s: u64) -> Foreign {
        Foreign {
            started_at: T0 + at,
            heard_ms: heard_s * 1000,
            duration_ms: 0,
            uri: String::new(),
            name: name.into(),
            artists: vec!["Band".into()],
            album: String::new(),
        }
    }

    fn all(s: &Store) -> Vec<(i64, String, i64)> {
        let db = s.db();
        let mut q = db.prepare("SELECT started_at, name, origin FROM plays ORDER BY started_at, name").unwrap();
        let rows = q.query_map([], |r| Ok((r.get::<_, i64>(0)? - T0, r.get(1)?, r.get(2)?))).unwrap();
        rows.map(Result::unwrap).collect()
    }

    fn own(at: i64, name: &str) -> Play {
        let track = Track {
            uri: "u".into(),
            name: name.into(),
            artists: vec![Named { id: String::new(), name: "Band".into() }],
            duration_ms: 200_000,
            ..Default::default()
        };
        Play { track: Arc::new(track), started_at: T0 + at, heard_ms: 200_000 }
    }

    #[test]
    fn upgrades_databases_from_before_0_4() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE plays (id INTEGER PRIMARY KEY, started_at INTEGER NOT NULL, heard_ms INTEGER NOT NULL,
             duration_ms INTEGER NOT NULL, counted INTEGER NOT NULL, uri TEXT NOT NULL, name TEXT NOT NULL,
             artists TEXT NOT NULL, album TEXT NOT NULL);
             INSERT INTO plays VALUES (1, 1760000000, 200000, 200000, 1, 'u', 'A', '[\"Band\"]', '');",
        )
        .unwrap();
        drop(old);
        for _ in 0..2 {
            let s = Store::open(&path).unwrap();
            assert_eq!(all(&s), [(0, "A".into(), 9)]);
        }
    }

    #[test]
    fn importing_twice_changes_nothing() {
        let s = Store::memory();
        // The same song twice within a minute is real: started, restarted.
        let rows = [row(0, "A", 20), row(30, "A", 200), row(300, "B", 5)];
        assert_eq!(s.add_foreign(Origin::Extended, &rows).unwrap(), 3);
        assert_eq!(s.add_foreign(Origin::Extended, &rows).unwrap(), 0);
        let counted: i64 = s.db().query_row("SELECT sum(counted) FROM plays", [], |r| r.get(0)).unwrap();
        assert_eq!(counted, 1);
    }

    #[test]
    fn own_entries_win_over_imported_ones() {
        let s = Store::memory();
        s.add_play(&own(0, "A")).unwrap();
        assert_eq!(s.add_foreign(Origin::Extended, &[row(4, "a", 198), row(900, "A", 100)]).unwrap(), 1);
        assert_eq!(all(&s), [(0, "A".into(), 9), (900, "A".into(), 3)]);
    }

    #[test]
    fn better_sources_replace_worse_ones() {
        let s = Store::memory();
        s.add_foreign(Origin::Recent, &[row(60, "A", 200), row(9 * DAY, "Z", 200)]).unwrap();
        s.add_foreign(Origin::Account, &[row(0, "A", 180), row(DAY, "B", 100)]).unwrap();
        assert_eq!(all(&s), [(0, "A".into(), 2), (DAY, "B".into(), 2), (9 * DAY, "Z".into(), 1)]);
        s.add_foreign(Origin::Extended, &[row(-DAY, "0", 100), row(5, "A", 180), row(2 * DAY, "C", 100)]).unwrap();
        let names = |s: &Store| all(s).into_iter().map(|r| format!("{}{}", r.1, r.2)).collect::<Vec<_>>();
        assert_eq!(names(&s), ["03", "A3", "C3", "Z1"]);
        // The other way round: nothing sneaks back in.
        assert_eq!(s.add_foreign(Origin::Account, &[row(DAY, "B", 100), row(3 * DAY, "D", 100)]).unwrap(), 1);
        assert_eq!(names(&s), ["03", "A3", "C3", "D2", "Z1"]);
    }

    #[test]
    fn a_song_in_a_loop_counts_every_time() {
        let s = Store::memory();
        let rows = [row(0, "A", 200), row(200, "A", 200), row(400, "A", 200)];
        assert_eq!(s.add_foreign(Origin::Recent, &rows).unwrap(), 3);
        assert_eq!(s.add_foreign(Origin::Recent, &rows).unwrap(), 0);
    }

    #[test]
    fn recent_songs_are_not_counted_twice() {
        let s = Store::memory();
        s.add_play(&own(0, "A")).unwrap();
        // Spotify reports the end of the song that Groove played.
        assert_eq!(s.add_foreign(Origin::Recent, &[row(200, "A", 200)]).unwrap(), 0);
        let later = Foreign { uri: "u".into(), ..row(5000, "A", 200) };
        assert_eq!(s.add_foreign(Origin::Recent, &[later]).unwrap(), 1);
        assert_eq!(s.add_foreign(Origin::Recent, &[row(5000, "A", 200)]).unwrap(), 0);
        // Groove notes a song when it ends, which may be after Spotify was asked.
        s.add_play(&own(4950, "A")).unwrap();
        assert_eq!(all(&s), [(0, "A".into(), 9), (4950, "A".into(), 9)]);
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
