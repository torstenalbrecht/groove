//! Plain data types and lenient parsers for Spotify's JSON.
//!
//! Spotify has added and removed response fields several times in 2026, so everything
//! that is not strictly required is optional instead of failing the whole page.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Kind {
    #[default]
    Track,
    /// Podcast episode inside a playlist. Kept so that positions stay correct, never played.
    Episode,
    /// Local file: can be moved and removed, but the API cannot add it back.
    Local,
    /// Spotify returned no item for this position.
    Missing,
    /// Music file on this computer, played without Spotify.
    File,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub uri: String,
    pub name: String,
    pub artists: Vec<Named>,
    pub album: Named,
    pub cover: Option<String>,
    pub duration_ms: u32,
    pub added_at: Option<String>,
    pub isrc: Option<String>,
    pub kind: Kind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Named {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub owner_id: String,
    pub owner_name: String,
    pub collaborative: bool,
    pub total: u32,
    pub snapshot: String,
    pub cover: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Album {
    pub id: String,
    pub name: String,
    pub artists: Vec<Named>,
    pub year: String,
    pub cover: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub cover: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SearchResult {
    pub query: String,
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_owned()
}

fn named(v: &Value) -> Named {
    Named { id: text(v, "id"), name: text(v, "name") }
}

fn named_list(v: &Value) -> Vec<Named> {
    v.as_array().map(|a| a.iter().map(named).collect()).unwrap_or_default()
}

/// The smallest image that is still at least 200 px wide.
fn cover(images: &Value) -> Option<String> {
    let images = images.as_array()?;
    images
        .iter()
        .filter(|i| i["width"].as_u64().unwrap_or(300) >= 200)
        .min_by_key(|i| i["width"].as_u64().unwrap_or(300))
        .or_else(|| images.first())
        .and_then(|i| i["url"].as_str())
        .map(str::to_owned)
}

impl Track {
    pub fn parse(v: &Value) -> Self {
        let uri = text(v, "uri");
        let kind = if v.is_null() {
            Kind::Missing
        } else if v["is_local"].as_bool() == Some(true) || uri.starts_with("spotify:local:") {
            Kind::Local
        } else if v["type"].as_str() == Some("episode") || uri.starts_with("spotify:episode:") {
            Kind::Episode
        } else {
            Kind::Track
        };
        Track {
            name: if kind == Kind::Missing { "Nicht mehr verfügbar".into() } else { text(v, "name") },
            uri,
            artists: named_list(&v["artists"]),
            album: named(&v["album"]),
            cover: cover(&v["album"]["images"]),
            duration_ms: v["duration_ms"].as_u64().unwrap_or(0) as u32,
            added_at: None,
            isrc: v["external_ids"]["isrc"].as_str().map(str::to_owned),
            kind,
        }
    }

    /// An entry of a playlist (`item`, formerly `track`) or of the liked songs (`track`).
    pub fn parse_entry(v: &Value) -> Self {
        let inner = if v["item"].is_object() { &v["item"] } else { &v["track"] };
        let mut t = Track::parse(inner);
        t.added_at = v["added_at"].as_str().map(str::to_owned);
        if v["is_local"].as_bool() == Some(true) {
            t.kind = Kind::Local;
        }
        t
    }

    pub fn playable(&self) -> bool {
        matches!(self.kind, Kind::Track | Kind::File) && !self.uri.is_empty()
    }

    pub fn artist_line(&self) -> String {
        self.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ")
    }
}

impl Playlist {
    pub fn parse(v: &Value) -> Self {
        // `tracks` became `items` in February 2026.
        let total = v["items"]["total"].as_u64().or(v["tracks"]["total"].as_u64());
        Playlist {
            id: text(v, "id"),
            name: text(v, "name"),
            owner_id: text(&v["owner"], "id"),
            owner_name: text(&v["owner"], "display_name"),
            collaborative: v["collaborative"].as_bool().unwrap_or(false),
            total: total.unwrap_or(0) as u32,
            snapshot: text(v, "snapshot_id"),
            cover: cover(&v["images"]),
        }
    }

    pub fn editable_by(&self, me: &str) -> bool {
        self.collaborative || (!me.is_empty() && self.owner_id == me)
    }
}

impl Album {
    pub fn parse(v: &Value) -> Self {
        Album {
            id: text(v, "id"),
            name: text(v, "name"),
            artists: named_list(&v["artists"]),
            year: text(v, "release_date").chars().take(4).collect(),
            cover: cover(&v["images"]),
        }
    }
}

impl Artist {
    pub fn parse(v: &Value) -> Self {
        Artist { id: text(v, "id"), name: text(v, "name"), cover: cover(&v["images"]) }
    }
}

/// `3:07` or `1:02:03`.
pub fn clock(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// `4 Std. 12 Min.` for totals.
pub fn long_time(ms: u64) -> String {
    let m = ms / 60_000;
    if m >= 60 { format!("{} Std. {} Min.", m / 60, m % 60) } else { format!("{m} Min.") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_new_and_old_playlist_entries() {
        let track = json!({"uri":"spotify:track:a","name":"A","type":"track","duration_ms":1000});
        let new = Track::parse_entry(&json!({"added_at":"2026-01-01T00:00:00Z","item":track}));
        let old = Track::parse_entry(&json!({"added_at":"2026-01-01T00:00:00Z","track":track}));
        assert_eq!(new, old);
        assert!(new.playable());
    }

    #[test]
    fn unplayable_entries_keep_their_place() {
        assert_eq!(Track::parse_entry(&json!({"item":null})).kind, Kind::Missing);
        let ep = json!({"item":{"type":"episode","uri":"spotify:episode:x","name":"E"}});
        assert_eq!(Track::parse_entry(&ep).kind, Kind::Episode);
        let local = json!({"is_local":true,"item":{"uri":"spotify:local:x","name":"L"}});
        assert_eq!(Track::parse_entry(&local).kind, Kind::Local);
    }

    #[test]
    fn picks_a_sensible_cover() {
        let v = json!([{"url":"l","width":640},{"url":"m","width":300},{"url":"s","width":64}]);
        assert_eq!(cover(&v).as_deref(), Some("m"));
        assert_eq!(cover(&json!([{"url":"s","width":64}])).as_deref(), Some("s"));
        assert_eq!(cover(&json!([{"url":"x","width":null}])).as_deref(), Some("x"));
    }

    #[test]
    fn formats_time() {
        assert_eq!(clock(187_000), "3:07");
        assert_eq!(clock(3_723_000), "1:02:03");
    }
}
