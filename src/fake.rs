//! A stand-in for Spotify with invented music, used by the tests and by `--demo`.
//! It enforces the limits of the real Web API so that violations show up here first.

use crate::engine::Sound;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

// ---- player --------------------------------------------------------------------------------------

pub enum Tape {
    /// Duration and start position.
    Load(u32, u32),
    Play(bool),
    Seek(u32),
    Stop,
}

/// Behaves like the player, but only the clock runs.
pub fn tape(say: impl Fn(Sound) + Send + 'static) -> mpsc::UnboundedSender<Tape> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (mut len, mut pos, mut since) = (0u32, 0u32, None::<Instant>);
        loop {
            let left = match since {
                Some(s) => Duration::from_millis(u64::from(len.saturating_sub(pos))).saturating_sub(s.elapsed()),
                None => Duration::from_secs(3600),
            };
            tokio::select! {
                t = rx.recv() => {
                    let now = pos + since.map_or(0, |s| s.elapsed().as_millis() as u32);
                    match t {
                        None => break,
                        Some(Tape::Load(l, p)) => {
                            (len, pos, since) = (l, p, Some(Instant::now()));
                            say(Sound::Accepted);
                            say(Sound::Loading(p));
                            say(Sound::Playing(p));
                        }
                        Some(Tape::Play(true)) => { since.get_or_insert_with(Instant::now); say(Sound::Playing(now)); }
                        Some(Tape::Play(false)) => { (pos, since) = (now, None); say(Sound::Paused(now)); }
                        Some(Tape::Stop) => since = None,
                        Some(Tape::Seek(p)) => {
                            pos = p;
                            since = since.map(|_| Instant::now());
                            say(Sound::Position(p));
                        }
                    }
                }
                _ = tokio::time::sleep(left) => if since.take().is_some() { say(Sound::Ended) },
            }
        }
    });
    tx
}

// ---- Web API -------------------------------------------------------------------------------------

#[derive(Default)]
pub struct World {
    tracks: BTreeMap<String, Value>,
    albums: BTreeMap<String, Value>,
    artists: BTreeMap<String, Value>,
    pub playlists: Vec<List>,
    pub liked: Vec<String>,
    /// Answers for the next requests: status and Retry-After.
    pub faults: VecDeque<(u16, Option<u64>)>,
    pub valid_token: String,
    /// What the last login asked for.
    pub scopes: String,
    pub calls: Vec<String>,
}

#[derive(Clone, Default)]
pub struct List {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub items: Vec<(String, String)>,
    pub version: u32,
}

pub type Shared = Arc<Mutex<World>>;

const PAGE: &str = "http://127.0.0.1";

pub async fn serve(world: World) -> (String, Shared) {
    let world = Arc::new(Mutex::new(world));
    let api = Router::new()
        .route("/me", get(|| async { Json(json!({"id":"toni","display_name":"Toni"})) }))
        .route("/me/playlists", get(my_playlists).post(create))
        .route("/me/tracks", get(liked))
        .route("/me/albums", get(my_albums))
        .route("/me/following", get(following))
        .route("/me/library", put(save).delete(unsave))
        .route("/me/library/contains", get(contains))
        .route("/playlists/{id}", get(playlist).put(rename))
        .route("/playlists/{id}/items", get(items).post(add).put(reorder))
        .route("/playlists/{id}/items", delete(remove))
        .route("/albums/{id}", get(album))
        .route("/albums/{id}/tracks", get(album_tracks))
        .route("/artists/{id}", get(artist))
        .route("/artists/{id}/albums", get(artist_albums))
        .route("/me/player/recently-played", get(recent))
        .route("/search", get(search))
        .layer(middleware::from_fn_with_state(world.clone(), gate));
    let app = Router::new()
        .nest("/v1", api)
        .route("/authorize", get(authorize))
        .route("/api/token", post(token))
        .route("/cover/{n}", get(cover))
        .with_state(world.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("loopback");
    let base = format!("{PAGE}:{}", listener.local_addr().expect("bound").port());
    {
        // Cover addresses need the port, which is only known now.
        let mut w = world.lock().unwrap();
        let w = &mut *w;
        for v in w.albums.values_mut().chain(w.artists.values_mut()) {
            let n = v["cover"].as_u64().unwrap_or(0);
            v["images"] = json!([{ "url": format!("{base}/cover/{n}"), "width": 300, "height": 300 }]);
        }
        for t in w.tracks.values_mut() {
            let id = t["album"]["id"].as_str().unwrap_or_default().to_owned();
            t["album"]["images"] = w.albums[&id]["images"].clone();
        }
    }
    tokio::spawn(async move { axum::serve(listener, app).await });
    (base, world)
}

type Q = Query<HashMap<String, String>>;
type S = State<Shared>;

async fn gate(State(w): S, req: Request, next: Next) -> Response {
    {
        let mut w = w.lock().unwrap();
        w.calls.push(format!("{} {}", req.method(), req.uri().path()));
        if let Some((status, wait)) = w.faults.pop_front() {
            if status == 403 {
                // Spotify's own words, and really not JSON.
                let text = "Check settings on developer.spotify.com/dashboard, the user may not be registered.";
                return (StatusCode::FORBIDDEN, text).into_response();
            }
            let mut r = error(status, "injected");
            if let Some(s) = wait {
                r.headers_mut().insert("retry-after", s.into());
            }
            return r;
        }
        let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default();
        if auth != format!("Bearer {}", w.valid_token) {
            return error(401, "The access token expired");
        }
    }
    next.run(req).await
}

fn error(status: u16, message: &str) -> Response {
    let body = Json(json!({"error": {"status": status, "message": message}}));
    (StatusCode::from_u16(status).unwrap(), body).into_response()
}

/// Agrees at once and sends the browser back, like Spotify does for a known app.
async fn authorize(State(w): S, Query(q): Q) -> axum::response::Redirect {
    w.lock().unwrap().scopes = q.get("scope").cloned().unwrap_or_default();
    let get = |k: &str| q.get(k).cloned().unwrap_or_default();
    axum::response::Redirect::to(&format!("{}?code=ok&state={}", get("redirect_uri"), get("state")))
}

pub fn browser(url: &str) -> anyhow::Result<()> {
    let url = url.to_owned();
    tokio::spawn(async move { reqwest::get(url).await.map(|r| log::info!("browser: {}", r.status())) });
    Ok(())
}

async fn token(State(w): S) -> Json<Value> {
    let w = w.lock().unwrap();
    Json(json!({"access_token": w.valid_token, "refresh_token": "next", "expires_in": 3600, "token_type": "Bearer"}))
}

fn page(q: &HashMap<String, String>, max: usize, all: Vec<Value>) -> Response {
    let num = |k: &str, d: usize| q.get(k).and_then(|v| v.parse().ok()).unwrap_or(d);
    let (limit, offset) = (num("limit", max.min(20)), num("offset", 0));
    if limit == 0 || limit > max {
        return error(400, "Invalid limit");
    }
    let total = all.len();
    let items: Vec<Value> = all.into_iter().skip(offset).take(limit).collect();
    let next = (offset + items.len() < total).then_some("more");
    Json(json!({"items": items, "total": total, "next": next, "offset": offset, "limit": limit})).into_response()
}

fn list_json(l: &List) -> Value {
    json!({
        "id": l.id, "name": l.name, "type": "playlist", "uri": format!("spotify:playlist:{}", l.id),
        "owner": {"id": l.owner, "display_name": if l.owner == "toni" { "Toni" } else { "Mira" }},
        "collaborative": false, "items": {"total": l.items.len()}, "images": null,
        "snapshot_id": format!("s{}", l.version),
    })
}

async fn my_playlists(State(w): S, Query(q): Q) -> Response {
    page(&q, 50, w.lock().unwrap().playlists.iter().map(list_json).collect())
}

async fn create(State(w): S, Json(b): Json<Value>) -> Response {
    let mut w = w.lock().unwrap();
    let l = List {
        id: format!("neu{}", w.playlists.len()),
        name: b["name"].as_str().unwrap_or_default().into(),
        owner: "toni".into(),
        ..Default::default()
    };
    w.playlists.insert(0, l.clone());
    (StatusCode::CREATED, Json(list_json(&l))).into_response()
}

fn with_list(w: &Shared, id: &str, f: impl FnOnce(&mut List) -> Option<()>) -> Response {
    let mut w = w.lock().unwrap();
    let Some(l) = w.playlists.iter_mut().find(|l| l.id == id) else { return error(404, "Not found") };
    if f(l).is_none() {
        return error(400, "Bad request");
    }
    l.version += 1;
    Json(json!({"snapshot_id": format!("s{}", l.version)})).into_response()
}

async fn playlist(State(w): S, Path(id): Path<String>) -> Response {
    match w.lock().unwrap().playlists.iter().find(|l| l.id == id) {
        Some(l) => Json(list_json(l)).into_response(),
        None => error(404, "Not found"),
    }
}

async fn rename(State(w): S, Path(id): Path<String>, Json(b): Json<Value>) -> Response {
    with_list(&w, &id, |l| {
        l.name = b["name"].as_str()?.into();
        Some(())
    })
}

async fn items(State(w): S, Path(id): Path<String>, Query(q): Q) -> Response {
    let w = w.lock().unwrap();
    let Some(l) = w.playlists.iter().find(|l| l.id == id) else { return error(404, "Not found") };
    let entry = |(uri, at): &(String, String)| {
        let item = match w.tracks.get(uri) {
            Some(t) => t.clone(),
            None if uri.starts_with("spotify:local:") => {
                json!({"uri": uri, "name": "Probenraum 3", "type": "track", "is_local": true, "duration_ms": 154_000,
                       "artists": [{"name": "Eigene Aufnahme"}], "album": {"name": "Lokale Datei"}})
            }
            None if uri.starts_with("spotify:episode:") => {
                json!({"uri": uri, "name": "Folge 12: Kabelsalat", "type": "episode", "duration_ms": 2_400_000})
            }
            None => Value::Null,
        };
        json!({"added_at": at, "is_local": uri.starts_with("spotify:local:"), "item": item})
    };
    page(&q, 100, l.items.iter().map(entry).collect())
}

fn uris(v: &Value) -> Option<Vec<String>> {
    let a = v.as_array()?;
    (a.len() <= 100).then(|| a.iter().filter_map(|u| u.as_str().map(str::to_owned)).collect())
}

async fn add(State(w): S, Path(id): Path<String>, Json(b): Json<Value>) -> Response {
    with_list(&w, &id, |l| {
        let new = uris(&b["uris"])?;
        if new.iter().any(|u| u.starts_with("spotify:local:")) {
            return None;
        }
        let at = b["position"].as_u64().map_or(l.items.len(), |p| p as usize);
        (at <= l.items.len()).then_some(())?;
        l.items.splice(at..at, new.into_iter().map(|u| (u, "2026-12-23T12:00:00Z".to_owned())));
        Some(())
    })
}

async fn remove(State(w): S, Path(id): Path<String>, Json(b): Json<Value>) -> Response {
    with_list(&w, &id, |l| {
        let gone: Vec<&str> = b["items"].as_array()?.iter().filter_map(|i| i["uri"].as_str()).collect();
        (gone.len() <= 100).then_some(())?;
        l.items.retain(|(u, _)| !gone.contains(&u.as_str()));
        Some(())
    })
}

async fn reorder(State(w): S, Path(id): Path<String>, Json(b): Json<Value>) -> Response {
    with_list(&w, &id, |l| {
        let n = |k: &str| b[k].as_u64().map(|n| n as usize);
        let m = crate::plan::Move { start: n("range_start")?, len: n("range_length")?, before: n("insert_before")? };
        (m.start + m.len <= l.items.len() && m.before <= l.items.len()).then_some(())?;
        m.apply(&mut l.items);
        Some(())
    })
}

async fn liked(State(w): S, Query(q): Q) -> Response {
    let w = w.lock().unwrap();
    let all = w.liked.iter().enumerate().map(|(i, u)| {
        json!({"added_at": format!("2026-{:02}-{:02}T08:00:00Z", 12 - i / 28 % 12, 28 - i % 28), "track": w.tracks[u]})
    });
    page(&q, 50, all.collect())
}

async fn recent(State(w): S) -> Response {
    let w = w.lock().unwrap();
    if !w.scopes.contains("user-read-recently-played") {
        return error(403, "Insufficient client scope");
    }
    let now = chrono::Utc::now();
    let items: Vec<Value> = w
        .liked
        .iter()
        .take(3)
        .enumerate()
        .map(|(i, u)| {
            let at = now - chrono::Duration::minutes(10 + 10 * i as i64);
            json!({"track": w.tracks[u], "played_at": at.to_rfc3339(), "context": null})
        })
        .collect();
    Json(json!({"items": items, "next": null})).into_response()
}

async fn my_albums(State(w): S, Query(q): Q) -> Response {
    page(&q, 50, w.lock().unwrap().albums.values().map(|a| json!({"album": a})).collect())
}

async fn following(State(w): S) -> Json<Value> {
    let w = w.lock().unwrap();
    Json(json!({"artists": {"items": w.artists.values().collect::<Vec<_>>(), "next": null}}))
}

fn query_uris(q: &HashMap<String, String>) -> Option<Vec<String>> {
    let v: Vec<String> = q.get("uris")?.split(',').map(str::to_owned).collect();
    (v.len() <= 40).then_some(v)
}

async fn save(State(w): S, Query(q): Q) -> Response {
    let Some(u) = query_uris(&q) else { return error(400, "uris") };
    w.lock().unwrap().liked.splice(0..0, u);
    StatusCode::OK.into_response()
}

async fn unsave(State(w): S, Query(q): Q) -> Response {
    let Some(u) = query_uris(&q) else { return error(400, "uris") };
    let mut w = w.lock().unwrap();
    w.liked.retain(|l| !u.contains(l));
    w.playlists.retain(|p| !u.contains(&format!("spotify:playlist:{}", p.id)));
    StatusCode::OK.into_response()
}

async fn contains(State(w): S, Query(q): Q) -> Response {
    let Some(u) = query_uris(&q) else { return error(400, "uris") };
    let w = w.lock().unwrap();
    Json(u.iter().map(|u| w.liked.contains(u)).collect::<Vec<_>>()).into_response()
}

async fn album(State(w): S, Path(id): Path<String>) -> Response {
    w.lock().unwrap().albums.get(&id).map_or_else(|| error(404, "Not found"), |a| Json(a.clone()).into_response())
}

async fn album_tracks(State(w): S, Path(id): Path<String>, Query(q): Q) -> Response {
    let w = w.lock().unwrap();
    page(&q, 50, w.tracks.values().filter(|t| t["album"]["id"] == id.as_str()).cloned().collect())
}

async fn artist(State(w): S, Path(id): Path<String>) -> Response {
    w.lock().unwrap().artists.get(&id).map_or_else(|| error(404, "Not found"), |a| Json(a.clone()).into_response())
}

async fn artist_albums(State(w): S, Path(id): Path<String>, Query(q): Q) -> Response {
    let w = w.lock().unwrap();
    page(&q, 10, w.albums.values().filter(|a| a["artists"][0]["id"] == id.as_str()).cloned().collect())
}

async fn search(State(w): S, Query(q): Q) -> Response {
    let limit: usize = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(5);
    if limit > 10 {
        return error(400, "Invalid limit");
    }
    let offset: usize = q.get("offset").and_then(|l| l.parse().ok()).unwrap_or(0);
    let needle = q.get("q").map(|s| s.to_lowercase()).unwrap_or_default();
    let types = q.get("type").cloned().unwrap_or_default();
    let w = w.lock().unwrap();
    let hit = |v: &Value| v.to_string().to_lowercase().contains(&needle);
    let pick = |kind: &str, all: Vec<Value>| {
        let found = all.into_iter().filter(hit).skip(offset).take(limit).collect();
        json!({"items": if types.split(',').any(|t| t == kind) { found } else { Vec::<Value>::new() }})
    };
    Json(json!({
        "tracks": pick("track", w.tracks.values().cloned().collect()),
        "albums": pick("album", w.albums.values().cloned().collect()),
        "artists": pick("artist", w.artists.values().cloned().collect()),
        "playlists": pick("playlist", w.playlists.iter().map(list_json).collect()),
    }))
    .into_response()
}

/// Simple generated sleeves: rings around a centre that differs per number.
async fn cover(Path(n): Path<u32>) -> Response {
    const PALETTE: [[u8; 3]; 6] =
        [[214, 93, 68], [48, 92, 130], [226, 176, 74], [86, 128, 98], [122, 78, 124], [52, 60, 72]];
    let (a, b) = (PALETTE[n as usize % 6], PALETTE[(n as usize % 6 + 1 + n as usize / 6 % 5) % 6]);
    let (cx, cy) = (60.0 + (n * 71 % 180) as f32, 60.0 + (n * 37 % 180) as f32);
    let img = image::RgbImage::from_fn(300, 300, |x, y| {
        let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
        image::Rgb(if ((d / (14.0 + (n % 5) as f32 * 7.0)) as u32).is_multiple_of(2) { a } else { b })
    });
    let mut out = std::io::Cursor::new(Vec::new());
    let _ = img.write_to(&mut out, image::ImageFormat::Png);
    ([("content-type", "image/png")], out.into_inner()).into_response()
}

// ---- invented music ------------------------------------------------------------------------------

impl World {
    pub fn demo() -> Self {
        // Album, year, songs.
        type Release = (&'static str, &'static str, &'static [&'static str]);
        let catalogue: [(&str, &[Release]); 7] = [
            (
                "Nebelkrähe",
                &[
                    (
                        "Zwischen den Deichen",
                        "2021",
                        &["Ebbe", "Sielwärter", "Zwischen den Deichen", "Wattwurm", "Letzte Fähre"],
                    ),
                    ("Kaltes Licht", "2024", &["Leuchtboje", "Kaltes Licht", "Treibeis", "Rauhreif", "Seenebel"]),
                ],
            ),
            (
                "Marta Quint",
                &[(
                    "Umsteigen in Kassel",
                    "2019",
                    &["Gleis 9", "Umsteigen in Kassel", "Bordbistro", "Verspätung", "Ruhebereich"],
                )],
            ),
            (
                "The Paper Lanterns",
                &[
                    ("Attic Weather", "2017", &["Attic Weather", "Moth Season", "Half a Ladder", "Tin Roof Morning"]),
                    ("Slow Ferry", "2023", &["Slow Ferry", "Harbour Clock", "Salt on the Window", "Two Postcards"]),
                ],
            ),
            (
                "Órbita Sur",
                &[("Tercer Turno", "2022", &["Tercer Turno", "Autopista", "Luz de Neón", "Kilómetro Cero"])],
            ),
            (
                "Kessel & Söhne",
                &[("Hochofen", "2016", &["Schichtbeginn", "Hochofen", "Förderband", "Pausenbrot", "Feierabend"])],
            ),
            ("夜間飛行", &[("都市の灯", "2020", &["終電", "都市の灯", "雨のホーム", "夜明け前"])]),
            ("Ida Fjell", &[("Hytte", "2025", &["Første snø", "Hytte", "Vedovn", "Langsom morgen", "Nordover"])]),
        ];
        let mut w = World { valid_token: "demo".into(), ..Default::default() };
        let (mut n, mut al) = (0u32, 0u32);
        for (ar, (artist, albums)) in catalogue.iter().enumerate() {
            let a = json!({"id": format!("ar{ar}"), "name": artist, "uri": format!("spotify:artist:ar{ar}")});
            let mut full = a.clone();
            full["cover"] = json!(ar + 3);
            w.artists.insert(format!("ar{ar}"), full);
            for (album, year, songs) in albums.iter() {
                al += 1;
                let id = format!("al{al:02}");
                w.albums.insert(
                    id.clone(),
                    json!({"id": id, "name": album, "release_date": format!("{year}-05-01"), "artists": [a], "cover": al}),
                );
                for song in songs.iter() {
                    n += 1;
                    w.add_track(n, song, &a, &id, album, 150_000 + n * 7919 % 170_000);
                }
            }
        }
        // A remaster on another release, for the duplicate search.
        let kessel = json!({"id": "ar4", "name": "Kessel & Söhne"});
        let id = w.tracks.values().find(|t| t["name"] == "Hochofen").map(|t| t["duration_ms"].as_u64().unwrap());
        w.add_track(90, "Hochofen - 2024 Remaster", &kessel, "al07", "Hochofen", id.unwrap() as u32 + 900);

        let u = |n: u32| format!("spotify:track:{n:022}");
        let list = |id: &str, name: &str, owner: &str, rows: Vec<String>| List {
            id: id.into(),
            name: name.into(),
            owner: owner.into(),
            items: rows
                .into_iter()
                .enumerate()
                .map(|(i, r)| (r, format!("2026-{:02}-{:02}T18:30:00Z", 1 + i * 5 % 12, 1 + i * 11 % 28)))
                .collect(),
            version: 1,
        };
        let mut fahrt: Vec<String> = [22, 6, 31, 12, 25, 1, 26, 17, 8, 29, 36, 14].map(u).into();
        fahrt.extend([
            u(25),
            "spotify:episode:e12".into(),
            u(33),
            u(90),
            "spotify:local:proberaum".into(),
            u(3),
            u(6),
            u(20),
        ]);
        w.playlists = vec![
            list("p1", "Lange Fahrt", "toni", fahrt),
            list("p2", "Küche, Sonntag", "toni", [16, 19, 34, 11, 21, 35, 2].map(u).into()),
            list("p3", "Konzentration", "toni", [32, 33, 34, 35, 36, 7, 9].map(u).into()),
            list("p4", "Lagerfeuer 2025", "mira", [24, 27, 13, 5, 18, 30].map(u).into()),
            list("p5", "Noch einsortieren", "toni", vec![]),
        ];
        w.liked = (1..=36).filter(|n| n % 3 != 0).map(u).collect();
        w
    }

    fn add_track(&mut self, n: u32, name: &str, artist: &Value, album_id: &str, album: &str, ms: u32) {
        let id = format!("{n:022}");
        let uri = format!("spotify:track:{id}");
        self.tracks.insert(
            uri.clone(),
            json!({"id": id, "uri": uri, "type": "track", "name": name, "artists": [artist], "duration_ms": ms,
                   "album": {"id": album_id, "name": album}, "external_ids": {"isrc": format!("XXX{n:09}")}}),
        );
    }
}

/// Fills the listening history of the demo with a plausible last quarter.
#[cfg(feature = "demo")]
pub fn invent_history(store: &crate::store::Store, world: &World) -> anyhow::Result<()> {
    use rand::{Rng, SeedableRng, rngs::StdRng};
    let mut rng = StdRng::seed_from_u64(5);
    let tracks: Vec<Arc<crate::model::Track>> =
        world.tracks.values().map(|t| Arc::new(crate::model::Track::parse(t))).collect();
    let now = chrono::Utc::now().timestamp();
    let mut old = Vec::new();
    for day in 0..1300i64 {
        for _ in 0..rng.random_range(0..16) {
            // Squaring favours the front of the list, so that there are clear favourites.
            let t = &tracks[(rng.random::<f32>().powi(2) * tracks.len() as f32) as usize];
            let hour = [7, 8, 8, 12, 17, 18, 18, 20, 21, 22][rng.random_range(0..10)];
            let at = now - day * 86_400 - now % 86_400 + hour * 3600 + rng.random_range(0..3600);
            if at < now && day < 90 {
                let heard = if rng.random_bool(0.15) { 12_000 } else { t.duration_ms.into() };
                store.add_play(&crate::store::Play { track: t.clone(), started_at: at, heard_ms: heard })?;
            } else if at < now {
                old.push(crate::store::Foreign {
                    started_at: at,
                    heard_ms: t.duration_ms.into(),
                    duration_ms: 0,
                    uri: t.uri.clone(),
                    name: t.name.clone(),
                    artists: t.artists.iter().map(|a| a.name.clone()).collect(),
                    album: t.album.name.clone(),
                });
            }
        }
    }
    store.add_foreign(crate::store::Origin::Extended, &old)?;
    Ok(())
}

/// Writes a short tagged file with a quiet tone.
pub fn make_song(
    dir: &std::path::Path,
    number: u32,
    title: &str,
    artist: &str,
    album: &str,
    seconds: f32,
) -> anyhow::Result<std::path::PathBuf> {
    use lofty::config::WriteOptions;
    use lofty::tag::{Accessor, Tag, TagExt, TagType};
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{number:02} {title}.wav"));
    const RATE: u32 = 8000;
    let samples = (RATE as f32 * seconds) as u32;
    let mut raw = Vec::with_capacity(samples as usize * 2 + 44);
    raw.extend(b"RIFF");
    raw.extend((36 + samples * 2).to_le_bytes());
    raw.extend(b"WAVEfmt ");
    raw.extend(16u32.to_le_bytes());
    for v in [1u16, 1] {
        raw.extend(v.to_le_bytes());
    }
    raw.extend(RATE.to_le_bytes());
    raw.extend((RATE * 2).to_le_bytes());
    for v in [2u16, 16] {
        raw.extend(v.to_le_bytes());
    }
    raw.extend(b"data");
    raw.extend((samples * 2).to_le_bytes());
    let pitch = 220.0 + number as f32 * 40.0;
    raw.extend((0..samples).flat_map(|i| {
        let wave = (i as f32 / RATE as f32 * pitch * std::f32::consts::TAU).sin();
        ((wave * 3000.0) as i16).to_le_bytes()
    }));
    std::fs::write(&path, raw)?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.into());
    tag.set_artist(artist.into());
    tag.set_album(album.into());
    tag.set_track(number);
    tag.save_to_path(&path, WriteOptions::default())?;
    Ok(path)
}
