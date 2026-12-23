//! Settings and file locations. `GROOVE_HOME` puts everything into one folder.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Paths {
    pub config: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
}

impl Paths {
    pub fn find() -> Result<Self> {
        let p = if let Some(home) = std::env::var_os("GROOVE_HOME") {
            Self::under(Path::new(&home))
        } else {
            let d = directories::ProjectDirs::from("", "", "Groove").context("Kein Home-Verzeichnis gefunden")?;
            Paths { config: d.config_dir().to_owned(), data: d.data_dir().to_owned(), cache: d.cache_dir().to_owned() }
        };
        p.create()?;
        Ok(p)
    }

    pub fn under(root: &Path) -> Self {
        Paths { config: root.join("config"), data: root.join("data"), cache: root.join("cache") }
    }

    pub fn create(&self) -> Result<()> {
        for dir in [&self.config, &self.data, &self.cache] {
            std::fs::create_dir_all(dir).with_context(|| format!("{} nicht anlegbar", dir.display()))?;
            // Login data and listening history are nobody else's business.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }

    pub fn settings(&self) -> PathBuf {
        self.config.join("settings.json")
    }
    pub fn token(&self) -> PathBuf {
        self.config.join("webapi-token.json")
    }
    pub fn credentials_dir(&self) -> PathBuf {
        self.config.join("playback")
    }
    pub fn audio_cache(&self) -> PathBuf {
        self.cache.join("audio")
    }
    pub fn covers(&self) -> PathBuf {
        self.cache.join("covers")
    }
    pub fn database(&self) -> PathBuf {
        self.data.join("groove.db")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Look {
    System,
    Hell,
    Dunkel,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub client_id: String,
    /// 96, 160 or 320 kbit/s.
    pub bitrate: u16,
    pub normalise: bool,
    pub audio_cache_mb: u64,
    pub volume: f32,
    pub record_history: bool,
    pub look: Look,
    /// Stable per installation so Spotify does not see a new device on every start.
    pub device_id: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            client_id: String::new(),
            bitrate: 320,
            normalise: true,
            audio_cache_mb: 512,
            volume: 0.7,
            record_history: true,
            look: Look::System,
            device_id: String::new(),
        }
    }
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let raw = std::fs::read(path).ok()?;
    serde_json::from_slice(&raw).map_err(|e| log::warn!("{}: {e}", path.display())).ok()
}

/// Writes atomically and readable for the current user only.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(&tmp).with_context(|| format!("{} nicht schreibbar", tmp.display()))?;
    f.write_all(&serde_json::to_vec_pretty(value)?)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}
