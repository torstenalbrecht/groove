//! OAuth: authorization code with PKCE and a one-shot listener on the loopback address.

use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

pub const WEB_API_REDIRECT: &str = "http://127.0.0.1:8989/callback";
pub const WEB_API_SCOPES: &[&str] = &[
    "playlist-read-private",
    "playlist-read-collaborative",
    "playlist-modify-private",
    "playlist-modify-public",
    "user-library-read",
    "user-library-modify",
    "user-follow-read",
    "user-follow-modify",
];
/// The same plus the list of recently played songs, only requested if the user wants that.
pub const WEB_API_SCOPES_AND_RECENT: &[&str] = &[
    "playlist-read-private",
    "playlist-read-collaborative",
    "playlist-modify-private",
    "playlist-modify-public",
    "user-library-read",
    "user-library-modify",
    "user-follow-read",
    "user-follow-modify",
    "user-read-recently-played",
];

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Token {
    pub access: String,
    pub refresh: String,
    /// Unix seconds.
    pub expires_at: i64,
}

impl Token {
    pub fn stale(&self) -> bool {
        chrono::Utc::now().timestamp() + 60 >= self.expires_at
    }
}

#[derive(Clone)]
pub struct OAuth {
    pub http: reqwest::Client,
    pub accounts: String,
    pub client_id: String,
    pub redirect: &'static str,
    pub scopes: &'static [&'static str],
}

#[derive(Debug)]
pub enum RefreshError {
    /// Spotify no longer accepts the refresh token; a new login is needed.
    Rejected(String),
    Other(anyhow::Error),
}

fn random(bytes: usize) -> String {
    let raw: Vec<u8> = (0..bytes).map(|_| rand::random()).collect();
    URL_SAFE_NO_PAD.encode(raw)
}

impl OAuth {
    /// Opens the browser through `open` and waits for the redirect.
    pub async fn login(&self, open: impl FnOnce(&str) -> Result<()>) -> Result<Token> {
        let redirect = Url::parse(self.redirect)?;
        let port = redirect.port().context("Redirect ohne Port")?;
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .with_context(|| format!("Port {port} ist belegt, die Anmeldung kann nicht zurückkehren"))?;
        let (verifier, state) = (random(48), random(16));
        open(self.authorize_url(&verifier, &state)?.as_str())?;
        let (code, mut stream) = tokio::time::timeout(LOGIN_TIMEOUT, wait_for_code(&listener, redirect.path(), &state))
            .await
            .map_err(|_| anyhow!("Anmeldung nach 5 Minuten abgebrochen"))??;
        let form = [
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", self.redirect),
            ("client_id", &self.client_id),
            ("code_verifier", &verifier),
        ];
        let result = self.token(&form, "").await.map_err(|e| match e {
            RefreshError::Rejected(why) => anyhow!("Spotify hat die Anmeldung abgelehnt: {why}"),
            RefreshError::Other(e) => e,
        });
        match &result {
            Ok(_) => {
                reply(
                    &mut stream,
                    "200 OK",
                    "Angemeldet",
                    "Du kannst dieses Fenster schließen. Weiter geht es in Groove.",
                )
                .await
            }
            Err(_) => {
                reply(&mut stream, "200 OK", "Nicht angemeldet", "Das hat nicht geklappt. Den Grund zeigt Groove an.")
                    .await
            }
        }
        result
    }

    fn authorize_url(&self, verifier: &str, state: &str) -> Result<Url> {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier));
        Ok(Url::parse_with_params(
            &format!("{}/authorize", self.accounts),
            [
                ("response_type", "code"),
                ("client_id", &self.client_id),
                ("redirect_uri", self.redirect),
                ("scope", &self.scopes.join(" ")),
                ("code_challenge_method", "S256"),
                ("code_challenge", &challenge),
                ("state", state),
            ],
        )?)
    }

    pub async fn refresh(&self, refresh: &str) -> Result<Token, RefreshError> {
        let form =
            [("grant_type", "refresh_token"), ("refresh_token", refresh), ("client_id", self.client_id.as_str())];
        self.token(&form, refresh).await
    }

    async fn token(&self, form: &[(&str, &str)], old_refresh: &str) -> Result<Token, RefreshError> {
        #[derive(Deserialize)]
        struct Reply {
            access_token: String,
            refresh_token: Option<String>,
            expires_in: i64,
        }
        let other = |e: reqwest::Error| RefreshError::Other(anyhow!(e).context("Spotify-Anmeldung nicht erreichbar"));
        let res = self.http.post(format!("{}/api/token", self.accounts)).form(form).send().await.map_err(other)?;
        if res.status() == 400 || res.status() == 401 {
            let v: serde_json::Value = res.json().await.unwrap_or_default();
            let part = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
            let why = format!("{} {}", part("error"), part("error_description")).trim().to_owned();
            log::warn!("token endpoint: {why}");
            return Err(RefreshError::Rejected(why));
        }
        let r: Reply = res.error_for_status().map_err(other)?.json().await.map_err(other)?;
        Ok(Token {
            access: r.access_token,
            refresh: r.refresh_token.unwrap_or_else(|| old_refresh.to_owned()),
            expires_at: chrono::Utc::now().timestamp() + r.expires_in,
        })
    }
}

/// Answers unrelated requests (favicon, port scans, wrong state) with 404 and keeps waiting.
async fn wait_for_code(listener: &TcpListener, path: &str, state: &str) -> Result<(String, TcpStream)> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let read = tokio::time::timeout(Duration::from_secs(5), request_target(&mut stream)).await;
        let Ok(Ok(target)) = read else { continue };
        let Ok(url) = Url::parse(&format!("http://127.0.0.1{target}")) else { continue };
        let get = |k: &str| url.query_pairs().find(|(q, _)| q == k).map(|(_, v)| v.into_owned());
        if url.path() != path || get("state").as_deref() != Some(state) {
            reply(&mut stream, "404 Not Found", "Nichts zu sehen", "Diese Seite gehört zu keiner Anmeldung.").await;
            continue;
        }
        if let Some(code) = get("code") {
            return Ok((code, stream));
        }
        let why = get("error").unwrap_or_default();
        reply(&mut stream, "200 OK", "Nicht angemeldet", "Die Anmeldung wurde abgebrochen.").await;
        if why == "access_denied" {
            bail!("Anmeldung im Browser abgebrochen");
        }
        bail!("Spotify meldet: {why}");
    }
}

async fn request_target(stream: &mut TcpStream) -> Result<String> {
    use tokio::io::AsyncReadExt;
    let mut reader = BufReader::new(stream.take(16 * 1024));
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let target = line.split_whitespace().nth(1).context("keine HTTP-Anfrage")?.to_owned();
    // Read the headers too; closing with unread input would reset the connection.
    let mut header = String::new();
    while reader.read_line(&mut header).await? > 2 {
        header.clear();
    }
    Ok(target)
}

async fn reply(stream: &mut TcpStream, status: &str, title: &str, text: &str) {
    let body = format!(
        "<!doctype html><html lang=\"de\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
         <title>Groove: {title}</title><style>body{{font:18px/1.5 system-ui;margin:20vh auto;max-width:28em;padding:0 1em;\
         color:#12292d;background:#eef3f2}}@media(prefers-color-scheme:dark){{body{{color:#e4eceb;background:#10242b}}}}\
         </style><h1>{title}</h1><p>{text}</p></html>"
    );
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all((head + &body).as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_matching_state_completes_the_login() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let wait = tokio::spawn(async move { wait_for_code(&listener, "/callback", "good").await });
        let get = |p: &str| reqwest::get(format!("{base}{p}"));
        assert_eq!(get("/favicon.ico").await.unwrap().status(), 404);
        assert_eq!(get("/callback?code=evil&state=bad").await.unwrap().status(), 404);
        let browser = tokio::spawn(get("/callback?code=fine&state=good"));
        let (code, mut stream) = wait.await.unwrap().unwrap();
        assert_eq!(code, "fine");
        reply(&mut stream, "200 OK", "t", "t").await;
        assert_eq!(browser.await.unwrap().unwrap().status(), 200);
    }

    #[test]
    fn challenge_matches_rfc_7636() {
        let o = OAuth {
            http: reqwest::Client::new(),
            accounts: "https://accounts.spotify.com".into(),
            client_id: "id".into(),
            redirect: WEB_API_REDIRECT,
            scopes: WEB_API_SCOPES,
        };
        let u = o.authorize_url("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk", "s").unwrap();
        assert!(u.as_str().contains("code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
    }
}
