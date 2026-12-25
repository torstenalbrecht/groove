//! Evaluates the listening history. Everything happens in the local database.

use crate::store::Store;
use anyhow::Result;
use chrono::{Datelike, Duration, Local, NaiveDate, TimeZone};
use rusqlite::{Connection, params};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Span {
    Week,
    #[default]
    Month,
    /// The last twelve months.
    Year,
    /// A calendar year.
    In(i32),
    All,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ranked {
    pub name: String,
    /// First artist; together with the name it identifies songs and albums.
    pub artist: String,
    pub detail: String,
    pub plays: u32,
    pub ms: u64,
    pub uri: String,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub span: Span,
    pub ms: u64,
    pub plays: u32,
    pub songs: u32,
    pub artists: u32,
    /// Listening time in the period before, if the history reaches back that far.
    pub before: Option<u64>,
    /// Artists heard for the first time ever.
    pub discovered: Option<u32>,
    /// (label, listening time) per day, month or year.
    pub bars: Vec<(String, u64)>,
    pub unit: &'static str,
    pub hours: [u64; 24],
    /// Monday first.
    pub weekdays: [u64; 7],
    pub best_day: Option<(NaiveDate, u64)>,
    /// Begin (Unix seconds) and length in ms of the longest listening without a real break.
    pub session: Option<(i64, u64)>,
    /// Longest run of days with music.
    pub streak: u32,
    pub top_songs: Vec<Ranked>,
    pub top_artists: Vec<Ranked>,
    pub top_albums: Vec<Ranked>,
    /// Calendar years with entries, newest first.
    pub years: Vec<i32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Focus {
    Song { name: String, artist: String },
    Album { name: String, artist: String },
    Artist(String),
}

#[derive(Clone, Debug)]
pub struct Detail {
    pub focus: Focus,
    pub plays: u32,
    pub ms: u64,
    pub first: i64,
    pub last: i64,
    pub bars: Vec<(String, u64)>,
    pub unit: &'static str,
    pub songs: Vec<Ranked>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Heard {
    pub at: i64,
    pub ms: u64,
    pub name: String,
    pub artist: String,
    /// Not recorded by Groove itself.
    pub foreign: bool,
}

/// A pause longer than this ends a session, in seconds.
const BREAK: i64 = 15 * 60;
const TOP: u32 = 100;
const FIRST_ARTIST: &str = "coalesce(json_extract(artists, '$[0]'), '')";
const ALL_ARTISTS: &str = "coalesce((SELECT group_concat(value, ', ') FROM json_each(artists)), '')";

fn midnight(d: NaiveDate) -> i64 {
    let t = d.and_hms_opt(0, 0, 0).unwrap_or_default();
    // Where the clocks change at midnight, the day starts a little later.
    Local.from_local_datetime(&t).earliest().map_or_else(|| t.and_utc().timestamp(), |t| t.timestamp())
}

pub fn local_day(at: i64) -> NaiveDate {
    chrono::DateTime::from_timestamp(at, 0).map_or(NaiveDate::MIN, |t| t.with_timezone(&Local).date_naive())
}

fn month_back(d: NaiveDate, n: i32) -> NaiveDate {
    let m = d.year() * 12 + d.month0() as i32 - n;
    NaiveDate::from_ymd_opt(m.div_euclid(12), m.rem_euclid(12) as u32 + 1, 1).unwrap_or(d)
}

/// First and last day of a period.
fn period(span: Span, today: NaiveDate, first: NaiveDate) -> (NaiveDate, NaiveDate) {
    match span {
        Span::Week => (today - Duration::days(6), today),
        Span::Month => (today - Duration::days(29), today),
        Span::Year => (month_back(today, 11), today),
        Span::In(y) => {
            let end = NaiveDate::from_ymd_opt(y, 12, 31).unwrap_or(today).min(today);
            (NaiveDate::from_ymd_opt(y, 1, 1).unwrap_or(today), end)
        }
        Span::All => (first.min(today), today),
    }
}

/// Sums up listening time per day, month or year, whatever gives a readable number of bars.
fn bars(times: &HashMap<NaiveDate, u64>, from: NaiveDate, to: NaiveDate) -> (Vec<(String, u64)>, &'static str) {
    let days = (to - from).num_days();
    let (unit, key): (_, fn(NaiveDate) -> NaiveDate) = match days {
        ..=62 => ("Tag", |d| d),
        63..=1100 => ("Monat", |d| d.with_day(1).unwrap_or(d)),
        _ => ("Jahr", |d| NaiveDate::from_ymd_opt(d.year(), 1, 1).unwrap_or(d)),
    };
    let mut sums: HashMap<NaiveDate, u64> = HashMap::new();
    for (d, ms) in times {
        *sums.entry(key(*d)).or_default() += ms;
    }
    let mut out = Vec::new();
    let mut d = key(from);
    while d <= to {
        let format = match unit {
            "Tag" => "%d.%m.",
            "Monat" => "%m/%y",
            _ => "%Y",
        };
        out.push((d.format(format).to_string(), sums.get(&d).copied().unwrap_or(0)));
        d = match unit {
            "Tag" => d + Duration::days(1),
            "Monat" => month_back(d, -1),
            _ => NaiveDate::from_ymd_opt(d.year() + 1, 1, 1).unwrap_or(NaiveDate::MAX),
        };
    }
    (out, unit)
}

fn ranked(db: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Ranked>> {
    let mut q = db.prepare(sql)?;
    let rows = q.query_map(args, |r| {
        Ok(Ranked {
            name: r.get(0)?,
            artist: r.get(1)?,
            detail: r.get(2)?,
            plays: r.get(3)?,
            ms: r.get::<_, i64>(4)? as u64,
            uri: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The same recording appears under several URIs, so songs are told apart by name and artist.
fn top_songs(db: &Connection, filter: &str, args: impl rusqlite::Params) -> Result<Vec<Ranked>> {
    let sql = format!(
        "SELECT name, {FIRST_ARTIST} a, {ALL_ARTISTS}, sum(counted) n, sum(heard_ms) ms, max(uri)
         FROM plays WHERE {filter} GROUP BY lower(name), lower(a) HAVING n > 0 ORDER BY n DESC, ms DESC LIMIT {TOP}"
    );
    ranked(db, &sql, args)
}

impl Store {
    pub fn stats(&self, span: Span) -> Result<Stats> {
        self.stats_at(span, Local::now().date_naive())
    }

    fn stats_at(&self, span: Span, today: NaiveDate) -> Result<Stats> {
        let db = self.db();
        let first: Option<i64> = db.query_row("SELECT min(started_at) FROM plays", [], |r| r.get(0))?;
        let mut s = Stats { span, ..Default::default() };
        let Some(first) = first.map(local_day) else { return Ok(s) };
        let (from, to) = period(span, today, first);
        let (a, b) = (midnight(from), midnight(to + Duration::days(1)));

        // One pass over the period for everything that depends on the time of day.
        let mut days: HashMap<NaiveDate, u64> = HashMap::new();
        let mut session = (0i64, 0u64);
        let mut last_end = i64::MIN / 2;
        {
            let mut q = db.prepare(
                "SELECT started_at, heard_ms FROM plays WHERE started_at >= ?1 AND started_at < ?2 ORDER BY started_at",
            )?;
            let mut rows = q.query([a, b])?;
            while let Some(r) = rows.next()? {
                let (at, ms) = (r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as u64);
                let Some(t) = chrono::DateTime::from_timestamp(at, 0).map(|t| t.with_timezone(&Local)) else {
                    continue;
                };
                *days.entry(t.date_naive()).or_default() += ms;
                s.hours[chrono::Timelike::hour(&t) as usize] += ms;
                s.weekdays[t.weekday().num_days_from_monday() as usize] += ms;
                session = if at - last_end > BREAK { (at, ms) } else { (session.0, session.1 + ms) };
                last_end = last_end.max(at + ms as i64 / 1000);
                if s.session.is_none_or(|best| session.1 > best.1) {
                    s.session = Some(session);
                }
            }
        }
        (s.bars, s.unit) = bars(&days, from, to);
        s.best_day = days.iter().map(|(d, ms)| (*d, *ms)).max_by_key(|(d, ms)| (*ms, *d));
        s.streak = streak(days.keys().copied().collect());

        (s.ms, s.plays, s.songs) = db.query_row(
            &format!(
                "SELECT coalesce(sum(heard_ms), 0), coalesce(sum(counted), 0),
                        count(DISTINCT CASE WHEN counted THEN lower(name) || char(31) || lower({FIRST_ARTIST}) END)
                 FROM plays WHERE started_at >= ?1 AND started_at < ?2"
            ),
            [a, b],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?, r.get(2)?)),
        )?;
        s.artists = db.query_row(
            "SELECT count(DISTINCT a.value) FROM plays, json_each(artists) a
             WHERE counted AND started_at >= ?1 AND started_at < ?2",
            [a, b],
            |r| r.get(0),
        )?;
        if first < from {
            s.discovered = Some(db.query_row(
                "SELECT count(*) FROM (SELECT min(started_at) m FROM plays, json_each(artists) a
                 WHERE counted GROUP BY a.value HAVING m >= ?1 AND m < ?2)",
                [a, b],
                |r| r.get(0),
            )?);
        }
        let earlier = from - (to - from) - Duration::days(1);
        if first <= earlier {
            let ms: i64 = db.query_row(
                "SELECT coalesce(sum(heard_ms), 0) FROM plays WHERE started_at >= ?1 AND started_at < ?2",
                [midnight(earlier), a],
                |r| r.get(0),
            )?;
            s.before = Some(ms as u64).filter(|ms| *ms > 0);
        }

        s.top_songs = top_songs(&db, "started_at >= ?1 AND started_at < ?2", [a, b])?;
        s.top_artists = ranked(
            &db,
            &format!(
                "SELECT a.value, a.value, '', sum(counted) n, sum(heard_ms) ms, '' FROM plays, json_each(artists) a
                 WHERE started_at >= ?1 AND started_at < ?2
                 GROUP BY a.value HAVING n > 0 ORDER BY n DESC, ms DESC LIMIT {TOP}"
            ),
            [a, b],
        )?;
        s.top_albums = ranked(
            &db,
            &format!(
                "SELECT album, {FIRST_ARTIST} a, {FIRST_ARTIST}, sum(counted) n, sum(heard_ms) ms, '' FROM plays
                 WHERE album <> '' AND started_at >= ?1 AND started_at < ?2
                 GROUP BY lower(album), lower(a) HAVING n > 0 ORDER BY n DESC, ms DESC LIMIT {TOP}"
            ),
            [a, b],
        )?;
        let mut q = db.prepare(
            "SELECT DISTINCT CAST(strftime('%Y', started_at, 'unixepoch', 'localtime') AS INTEGER) y
             FROM plays ORDER BY y DESC",
        )?;
        s.years = q.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(s)
    }

    /// Everything about one song, album or artist, over the whole history.
    pub fn detail(&self, focus: Focus) -> Result<Option<Detail>> {
        let db = self.db();
        let (filter, x, y) = match &focus {
            Focus::Song { name, artist } => (
                format!("lower(name) = lower(?1) AND lower({FIRST_ARTIST}) = lower(?2)"),
                name.as_str(),
                artist.as_str(),
            ),
            Focus::Album { name, artist } => (
                format!("lower(album) = lower(?1) AND lower({FIRST_ARTIST}) = lower(?2)"),
                name.as_str(),
                artist.as_str(),
            ),
            Focus::Artist(a) => {
                ("?2 = '' AND EXISTS (SELECT 1 FROM json_each(artists) WHERE value = ?1)".to_owned(), a.as_str(), "")
            }
        };
        let mut days: HashMap<NaiveDate, u64> = HashMap::new();
        let (mut plays, mut ms, mut first, mut last) = (0, 0, i64::MAX, 0);
        {
            let mut q = db.prepare(&format!("SELECT started_at, heard_ms, counted FROM plays WHERE {filter}"))?;
            let mut rows = q.query(params![x, y])?;
            while let Some(r) = rows.next()? {
                let (at, heard) = (r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as u64);
                *days.entry(local_day(at)).or_default() += heard;
                plays += r.get::<_, u32>(2)?;
                ms += heard;
                (first, last) = (first.min(at), last.max(at));
            }
        }
        if days.is_empty() {
            return Ok(None);
        }
        let (bars, unit) = bars(&days, month_back(local_day(first), 0), Local::now().date_naive().max(local_day(last)));
        let songs =
            if matches!(focus, Focus::Song { .. }) { Vec::new() } else { top_songs(&db, &filter, params![x, y])? };
        Ok(Some(Detail { focus, plays, ms, first, last, bars, unit, songs }))
    }

    /// The newest entries first; every word of the search has to appear somewhere.
    pub fn history(&self, search: &str, limit: usize) -> Result<Vec<Heard>> {
        let search = search.to_lowercase();
        let words: Vec<&str> = search.split_whitespace().collect();
        let db = self.db();
        let mut q = db.prepare(&format!(
            "SELECT started_at, heard_ms, name, {ALL_ARTISTS}, origin < 9, album FROM plays ORDER BY started_at DESC"
        ))?;
        let mut rows = q.query([])?;
        let mut out = Vec::new();
        while out.len() < limit
            && let Some(r) = rows.next()?
        {
            let h = Heard {
                at: r.get(0)?,
                ms: r.get::<_, i64>(1)?.max(0) as u64,
                name: r.get(2)?,
                artist: r.get(3)?,
                foreign: r.get(4)?,
            };
            // Not in SQL, because SQLite only knows upper and lower case for ASCII.
            if !words.is_empty() {
                let text = format!("{} {} {}", h.name, h.artist, r.get::<_, String>(5)?).to_lowercase();
                if !words.iter().all(|w| text.contains(w)) {
                    continue;
                }
            }
            out.push(h);
        }
        Ok(out)
    }
}

fn streak(mut days: Vec<NaiveDate>) -> u32 {
    days.sort_unstable();
    let (mut best, mut run) = (0, 0);
    let mut last = None;
    for d in days {
        run = if last == d.pred_opt() { run + 1 } else { 1 };
        last = Some(d);
        best = best.max(run);
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Named, Track};
    use crate::store::{Foreign, Origin, Play};
    use std::sync::Arc;

    fn at(day: u32, hour: u32, minute: u32) -> i64 {
        Local.with_ymd_and_hms(2026, 12, day, hour, minute, 0).unwrap().timestamp()
    }

    fn play(name: &str, artists: &[&str], started_at: i64, heard_ms: u64) -> Play {
        let track = Track {
            uri: format!("spotify:track:{name}"),
            name: name.into(),
            artists: artists.iter().map(|a| Named { id: String::new(), name: a.to_string() }).collect(),
            album: Named { id: String::new(), name: "Album".into() },
            duration_ms: 200_000,
            ..Default::default()
        };
        Play { track: Arc::new(track), started_at, heard_ms }
    }

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 23).unwrap()
    }

    #[test]
    fn statistics_add_up() {
        let s = Store::memory();
        s.add_play(&play("A", &["X", "Y"], at(23, 9, 0), 200_000)).unwrap();
        s.add_play(&play("a", &["X"], at(22, 9, 0), 100_000)).unwrap(); // the same song from another release
        s.add_play(&play("B", &["X"], at(22, 21, 0), 10_000)).unwrap(); // skipped
        s.add_play(&play("C", &["Z"], at(1, 21, 0), 50_000)).unwrap(); // outside the week

        let w = s.stats_at(Span::Week, today()).unwrap();
        assert_eq!((w.ms, w.plays, w.songs, w.artists), (310_000, 2, 1, 2));
        assert_eq!((w.bars.len(), w.unit), (7, "Tag"));
        assert_eq!(w.bars[6], ("23.12.".into(), 200_000));
        assert_eq!(w.bars[5].1, 110_000);
        assert_eq!((w.hours[9], w.hours[21]), (300_000, 10_000));
        assert_eq!((w.weekdays[1], w.weekdays[2]), (110_000, 200_000)); // Tuesday, Wednesday
        assert_eq!((w.top_songs.len(), w.top_songs[0].plays), (1, 2));
        assert_eq!((w.top_artists.len(), w.top_albums[0].plays), (2, 2));
        assert_eq!((w.discovered, w.before), (Some(2), None));
        assert_eq!((w.best_day.unwrap().1, w.streak), (200_000, 2));

        assert_eq!(s.stats_at(Span::Month, today()).unwrap().plays, 3);
        let y = s.stats_at(Span::Year, today()).unwrap();
        assert_eq!((y.bars.len(), y.bars[0].0.as_str(), y.bars[11].0.as_str()), (12, "01/26", "12/26"));
        assert_eq!((y.years.as_slice(), y.discovered), ([2026].as_slice(), None));
        assert_eq!(s.stats_at(Span::In(2026), today()).unwrap().plays, 3);
        assert_eq!(s.stats_at(Span::In(2025), today()).unwrap().plays, 0);
        assert_eq!(s.stats_at(Span::All, today()).unwrap().plays, 3);
    }

    #[test]
    fn sessions_end_with_a_long_break() {
        let s = Store::memory();
        for (h, m) in [(9, 0), (9, 4), (9, 8), (11, 0), (11, 4)] {
            s.add_play(&play("A", &["X"], at(20, h, m), 200_000)).unwrap();
        }
        assert_eq!(s.stats_at(Span::Week, today()).unwrap().session, Some((at(20, 9, 0), 600_000)));
        assert_eq!(streak(vec![]), 0);
    }

    #[test]
    fn compares_with_the_period_before() {
        let s = Store::memory();
        s.add_play(&play("A", &["X"], at(23, 9, 0), 200_000)).unwrap();
        s.add_play(&play("A", &["X"], at(12, 9, 0), 100_000)).unwrap();
        s.add_play(&play("A", &["X"], at(10, 0, 0), 50_000)).unwrap(); // first day of the week before
        assert_eq!(s.stats_at(Span::Week, today()).unwrap().before, Some(150_000));
        s.add_play(&play("A", &["X"], at(1, 0, 0), 50_000)).unwrap();
        assert_eq!(s.stats_at(Span::Week, today()).unwrap().before, Some(150_000));
    }

    #[test]
    fn details_and_history() {
        let s = Store::memory();
        assert_eq!(s.stats(Span::All).unwrap().plays, 0);
        s.add_play(&play("A", &["X", "Y"], at(20, 9, 0), 200_000)).unwrap();
        s.add_play(&play("B", &["Y"], at(21, 9, 0), 200_000)).unwrap();
        let old = Foreign {
            started_at: at(1, 9, 0) - 5 * 365 * 86_400,
            heard_ms: 60_000,
            duration_ms: 0,
            uri: String::new(),
            name: "B".into(),
            artists: vec!["Y".into()],
            album: String::new(),
        };
        s.add_foreign(Origin::Account, &[old]).unwrap();
        let d = s.detail(Focus::Artist("Y".into())).unwrap().unwrap();
        assert_eq!((d.plays, d.ms, d.songs.len(), d.songs[0].name.as_str(), d.unit), (3, 460_000, 2, "B", "Jahr"));
        let d = s.detail(Focus::Song { name: "b".into(), artist: "Y".into() }).unwrap().unwrap();
        assert_eq!((d.plays, d.last), (2, at(21, 9, 0)));
        let d = s.detail(Focus::Album { name: "Album".into(), artist: "X".into() }).unwrap().unwrap();
        assert_eq!(d.plays, 1);
        assert!(s.detail(Focus::Artist("?".into())).unwrap().is_none());
        let h = s.history("", 10).unwrap();
        assert_eq!((h.len(), h[0].name.as_str(), h[2].foreign), (3, "B", true));
        assert_eq!(s.history(" Y a x", 10).unwrap().len(), 1);
    }

    /// Ten years of daily listening have to stay usable.
    #[test]
    fn copes_with_a_long_history() {
        let s = Store::memory();
        let begin = at(1, 0, 0) - 3600 * 86_400;
        let rows: Vec<Foreign> = (0..150_000i64)
            .map(|i| Foreign {
                started_at: begin + i * 2000,
                heard_ms: 180_000,
                duration_ms: 0,
                uri: format!("spotify:track:{}", i * 7919 % 9000),
                name: format!("Song {}", i * 7919 % 9000),
                artists: vec![format!("Artist {}", i * 7919 % 9000 % 700)],
                album: format!("Album {}", i * 7919 % 9000 % 1500),
            })
            .collect();
        let t = std::time::Instant::now();
        assert_eq!(s.add_foreign(Origin::Extended, &rows).unwrap(), 150_000);
        let import = t.elapsed();
        let t = std::time::Instant::now();
        let all = s.stats_at(Span::All, today()).unwrap();
        println!("import {import:?}, everything {:?}", t.elapsed());
        assert_eq!((all.plays, all.top_songs.len()), (150_000, 100));
        let t = std::time::Instant::now();
        s.detail(Focus::Artist("Artist 5".into())).unwrap().unwrap();
        println!("detail {:?}", t.elapsed());
    }
}
