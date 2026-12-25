//! The part of Spotify's Web API that Groove needs, as of the December 2026 changelog.

use crate::auth::{OAuth, RefreshError, Token};
use crate::config;
use crate::model::*;
use crate::plan;
use crate::store::Foreign;
use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::Mutex;

/// Spotify sometimes asks for waits of many hours; do not sit those out silently.
const MAX_WAIT: u64 = 60;
const TRIES: u32 = 4;

pub struct Api {
    base: String,
    oauth: OAuth,
    token: Mutex<Token>,
    token_file: PathBuf,
}

/// Marks errors that only a new login can fix.
#[derive(Debug)]
pub struct LoginNeeded;
impl std::fmt::Display for LoginNeeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Bitte in den Einstellungen neu bei Spotify anmelden")
    }
}
impl std::error::Error for LoginNeeded {}

type Query<'a> = &'a [(&'a str, String)];

impl Api {
    pub fn new(base: String, oauth: OAuth, token: Token, token_file: PathBuf) -> Self {
        Api { base, oauth, token: Mutex::new(token), token_file }
    }

    async fn access(&self, rejected: Option<&str>) -> Result<String> {
        let mut t = self.token.lock().await;
        // Another task may have refreshed while this one waited for the lock.
        if t.stale() || rejected == Some(t.access.as_str()) {
            *t = self.oauth.refresh(&t.refresh).await.map_err(|e| match e {
                RefreshError::Rejected(_) => anyhow!(LoginNeeded),
                RefreshError::Other(e) => e,
            })?;
            config::write_json(&self.token_file, &*t)?;
        }
        Ok(t.access.clone())
    }

    async fn call(&self, method: Method, path: &str, query: Query<'_>, body: Option<Value>) -> Result<Value> {
        let url = if path.starts_with("http") { path.to_owned() } else { format!("{}{path}", self.base) };
        let mut access = self.access(None).await?;
        let mut renewed = false;
        for attempt in 0..TRIES {
            let mut req = self.oauth.http.request(method.clone(), &url).bearer_auth(&access).query(query);
            match &body {
                Some(b) => req = req.json(b),
                None if method != Method::GET => req = req.header("Content-Length", 0),
                None => {}
            }
            let last = attempt + 1 == TRIES;
            // Repeating an add or a range move could apply it twice. Those are only retried
            // when Spotify certainly did not process them: no connection, or 429.
            let once = method == Method::POST || (method == Method::PUT && path.ends_with("/items"));
            let repeatable = !once && !last;
            let res = match req.send().await {
                Ok(r) => r,
                Err(e) if (e.is_connect() && !last) || (e.is_timeout() && repeatable) => {
                    log::warn!("{method} {path}: {e}");
                    tokio::time::sleep(Duration::from_millis(500 << attempt)).await;
                    continue;
                }
                Err(e) => return Err(anyhow!(e.without_url()).context("Spotify ist nicht erreichbar")),
            };
            let status = res.status();
            if status.is_success() {
                let raw = res.bytes().await.context("Antwort abgebrochen")?;
                return Ok(serde_json::from_slice(&raw).unwrap_or(Value::Null));
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                let wait = res.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse().ok()).unwrap_or(2);
                if last || wait > MAX_WAIT {
                    bail!("Spotify drosselt gerade. Neuer Versuch möglich in {}", waiting(wait));
                }
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            if status == StatusCode::UNAUTHORIZED && !renewed {
                renewed = true;
                access = self.access(Some(&access)).await?;
                continue;
            }
            if status.is_server_error() && repeatable {
                tokio::time::sleep(Duration::from_millis(500 << attempt)).await;
                continue;
            }
            // Some refusals, such as an account that is not registered for the app, are plain text.
            let raw = res.text().await.unwrap_or_default();
            let v: Value = serde_json::from_str(&raw).unwrap_or_default();
            let detail = v["error"]["message"].as_str().unwrap_or(&raw).trim().chars().take(300).collect::<String>();
            log::warn!("{method} {path}: {status} {detail}");
            bail!(match status.as_u16() {
                401 => return Err(anyhow!(LoginNeeded)),
                403 => format!("Spotify erlaubt das nicht: {}", explain(&detail)),
                404 => "Bei Spotify nicht gefunden oder nicht freigegeben".to_owned(),
                s if s >= 500 => format!("Spotify hat gerade ein Problem ({s})"),
                s => format!("Spotify meldet {s}: {detail}"),
            });
        }
        bail!("Spotify antwortet nicht")
    }

    async fn get(&self, path: &str, query: Query<'_>) -> Result<Value> {
        self.call(Method::GET, path, query, None).await
    }

    /// Walks all pages and hands each one to `page`.
    async fn pages(&self, path: &str, limit: usize, extra: Query<'_>, mut page: impl FnMut(&[Value])) -> Result<()> {
        let mut offset = 0;
        loop {
            let mut q = extra.to_vec();
            q.push(("limit", limit.to_string()));
            q.push(("offset", offset.to_string()));
            let v = self.get(path, &q).await?;
            let items = v["items"].as_array().map(Vec::as_slice).unwrap_or_default();
            page(items);
            offset += items.len();
            if items.is_empty() || v["next"].is_null() {
                return Ok(());
            }
        }
    }

    pub async fn me(&self) -> Result<Named> {
        let v = self.get("/me", &[]).await?;
        let id = v["id"].as_str().unwrap_or_default().to_owned();
        Ok(Named { name: v["display_name"].as_str().unwrap_or(&id).to_owned(), id })
    }

    pub async fn playlists(&self) -> Result<Vec<Playlist>> {
        let mut out = Vec::new();
        self.pages("/me/playlists", 50, &[], |p| {
            out.extend(p.iter().filter(|v| v.is_object()).map(Playlist::parse));
        })
        .await?;
        Ok(out)
    }

    pub async fn saved_albums(&self) -> Result<Vec<Album>> {
        let mut out = Vec::new();
        self.pages("/me/albums", 50, &[], |p| out.extend(p.iter().map(|v| Album::parse(&v["album"])))).await?;
        Ok(out)
    }

    pub async fn followed_artists(&self) -> Result<Vec<Artist>> {
        let mut out: Vec<Artist> = Vec::new();
        loop {
            let mut q = vec![("type", "artist".to_owned()), ("limit", "50".to_owned())];
            if let Some(a) = out.last() {
                q.push(("after", a.id.clone()));
            }
            let v = self.get("/me/following", &q).await?;
            let items = v["artists"]["items"].as_array().cloned().unwrap_or_default();
            out.extend(items.iter().map(Artist::parse));
            if items.is_empty() || v["artists"]["next"].is_null() {
                out.sort_by_key(|a| a.name.to_lowercase());
                return Ok(out);
            }
        }
    }

    /// Number of liked songs and the newest ones; enough to see whether anything changed.
    pub async fn liked_head(&self) -> Result<(usize, Vec<Track>)> {
        let v = self.get("/me/tracks", &[("limit", "50".into()), ("offset", "0".into())]).await?;
        let items = v["items"].as_array().map(|a| a.iter().map(Track::parse_entry).collect()).unwrap_or_default();
        Ok((v["total"].as_u64().unwrap_or(0) as usize, items))
    }

    pub async fn liked(&self, mut page: impl FnMut(Vec<Track>)) -> Result<()> {
        self.pages("/me/tracks", 50, &[], |p| page(p.iter().map(Track::parse_entry).collect())).await
    }

    pub async fn snapshot(&self, playlist: &str) -> Result<String> {
        let v = self.get(&format!("/playlists/{playlist}"), &[("fields", "snapshot_id".into())]).await?;
        Ok(v["snapshot_id"].as_str().unwrap_or_default().to_owned())
    }

    pub async fn playlist_items(&self, playlist: &str, mut page: impl FnMut(Vec<Track>)) -> Result<()> {
        let path = format!("/playlists/{playlist}/items");
        self.pages(&path, 100, &[], |p| page(p.iter().map(Track::parse_entry).collect())).await
    }

    pub async fn album(&self, id: &str) -> Result<(Album, Vec<Track>)> {
        let v = self.get(&format!("/albums/{id}"), &[]).await?;
        let album = Album::parse(&v);
        let mut tracks = Vec::new();
        self.pages(&format!("/albums/{id}/tracks"), 50, &[], |p| {
            tracks.extend(p.iter().map(|t| Track {
                album: Named { id: album.id.clone(), name: album.name.clone() },
                cover: album.cover.clone(),
                ..Track::parse(t)
            }));
        })
        .await?;
        Ok((album, tracks))
    }

    pub async fn artist(&self, id: &str) -> Result<(Artist, Vec<Album>)> {
        let artist = Artist::parse(&self.get(&format!("/artists/{id}"), &[]).await?);
        let mut albums = Vec::new();
        let groups = [("include_groups", "album,single".to_owned())];
        self.pages(&format!("/artists/{id}/albums"), 10, &groups, |p| albums.extend(p.iter().map(Album::parse)))
            .await?;
        Ok((artist, albums))
    }

    /// Music only: podcasts, episodes and audiobooks are never requested.
    pub async fn search(&self, query: &str) -> Result<SearchResult> {
        let ask = |kind: &'static str, offset: usize| {
            let q = [
                ("q", query.to_owned()),
                ("type", kind.to_owned()),
                ("limit", "10".to_owned()),
                ("offset", offset.to_string()),
            ];
            async move { self.get("/search", &q).await }
        };
        // Ten hits per request is the maximum, so fetch the first 30 songs in three parts.
        let (first, second, third) =
            tokio::try_join!(ask("track,album,artist,playlist", 0), ask("track", 10), ask("track", 20))?;
        fn list<T>(v: &Value, key: &str, f: fn(&Value) -> T) -> Vec<T> {
            let items = v[key]["items"].as_array();
            items.map(|a| a.iter().filter(|v| v.is_object()).map(f).collect()).unwrap_or_default()
        }
        Ok(SearchResult {
            query: query.to_owned(),
            tracks: [&first, &second, &third].iter().flat_map(|v| list(v, "tracks", Track::parse)).collect(),
            albums: list(&first, "albums", Album::parse),
            artists: list(&first, "artists", Artist::parse),
            playlists: list(&first, "playlists", Playlist::parse),
        })
    }

    /// The last 50 songs on any device. Spotify keeps no more than that.
    pub async fn recent(&self) -> Result<Vec<Foreign>> {
        let v = self.get("/me/player/recently-played", &[("limit", "50".into())]).await?;
        let items = v["items"].as_array().map(Vec::as_slice).unwrap_or_default();
        let read = |i: &Value| {
            let t = Track::parse(&i["track"]);
            let end = chrono::DateTime::parse_from_rfc3339(i["played_at"].as_str()?).ok()?;
            // How long the song was really heard is not part of the answer.
            (t.kind == Kind::Track).then(|| Foreign {
                started_at: end.timestamp() - i64::from(t.duration_ms) / 1000,
                heard_ms: t.duration_ms.into(),
                duration_ms: t.duration_ms,
                uri: t.uri,
                name: t.name,
                artists: t.artists.into_iter().map(|a| a.name).collect(),
                album: t.album.name,
            })
        };
        Ok(items.iter().filter_map(read).collect())
    }

    pub async fn set_saved(&self, uris: &[String], saved: bool) -> Result<()> {
        let method = if saved { Method::PUT } else { Method::DELETE };
        for r in plan::chunks(uris.len(), 40) {
            self.call(method.clone(), "/me/library", &[("uris", uris[r].join(","))], None).await?;
        }
        Ok(())
    }

    pub async fn create_playlist(&self, name: &str) -> Result<Playlist> {
        let body = json!({ "name": name, "public": false });
        Ok(Playlist::parse(&self.call(Method::POST, "/me/playlists", &[], Some(body)).await?))
    }

    pub async fn rename_playlist(&self, id: &str, name: &str) -> Result<()> {
        self.call(Method::PUT, &format!("/playlists/{id}"), &[], Some(json!({ "name": name }))).await?;
        Ok(())
    }

    /// `at: None` appends.
    pub async fn add_items(&self, id: &str, uris: &[String], at: Option<usize>) -> Result<()> {
        for r in plan::chunks(uris.len(), 100) {
            let mut body = json!({ "uris": uris[r.clone()] });
            if let Some(at) = at {
                body["position"] = json!(at + r.start);
            }
            self.call(Method::POST, &format!("/playlists/{id}/items"), &[], Some(body)).await?;
        }
        Ok(())
    }

    pub async fn delete_items(&self, id: &str, uris: &[String]) -> Result<()> {
        for r in plan::chunks(uris.len(), 100) {
            let items: Vec<Value> = uris[r].iter().map(|u| json!({ "uri": u })).collect();
            self.call(Method::DELETE, &format!("/playlists/{id}/items"), &[], Some(json!({ "items": items }))).await?;
        }
        Ok(())
    }

    pub async fn move_items(&self, id: &str, m: &plan::Move) -> Result<()> {
        let body = json!({ "range_start": m.start, "range_length": m.len, "insert_before": m.before });
        self.call(Method::PUT, &format!("/playlists/{id}/items"), &[], Some(body)).await?;
        Ok(())
    }
}

/// Adds what to do about the refusals that a new user is likely to meet.
fn explain(detail: &str) -> String {
    let d = detail.to_lowercase();
    if d.contains("<html") {
        return "Spotify blockt diese Internetverbindung. Meist liegt das an einem VPN oder Proxy; ohne geht es in der Regel".into();
    }
    let hint = if d.contains("premium") {
        "Das Konto, mit dem die App im Spotify-Dashboard angelegt wurde, braucht aktives Premium. Nach einem Abo-Wechsel kann es einige Stunden dauern."
    } else if d.contains("registered") || d.contains("allowlist") {
        "Dieses Konto ist für deine App nicht freigeschaltet. Trage es im Spotify-Dashboard unter „User Management“ ein, oder melde dich mit dem Konto an, dem die App gehört."
    } else {
        ""
    };
    match (detail, hint) {
        ("", _) => "ohne Begründung (403)".to_owned(),
        (d, "") => d.to_owned(),
        (d, h) => format!("{h} (Originalmeldung: {d})"),
    }
}

fn waiting(secs: u64) -> String {
    match secs {
        0..=90 => format!("{secs} Sekunden"),
        91..=5400 => format!("{} Minuten", secs.div_ceil(60)),
        _ => format!("{} Stunden", secs.div_ceil(3600)),
    }
}
