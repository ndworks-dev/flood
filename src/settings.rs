//! User preferences, kept as JSON next to the session state.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::i18n::Language;
use crate::window::WindowState;

pub const DEFAULT_PEER_LIMIT: u32 = 200;
/// Connections per HTTP download: few enough that servers don't block us.
pub const DEFAULT_CONNECTIONS: u32 = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub download_dir: PathBuf,
    /// Show the add dialog (folder and file choice) for each new torrent.
    pub ask_on_add: bool,
    /// 0 means unlimited.
    pub download_limit_kib: u32,
    pub upload_limit_kib: u32,
    /// Connected peers per torrent. librqbit reads it when the session
    /// starts, so a change applies after a restart.
    pub peer_limit: u32,
    /// Connections per HTTP download, 1 to 32.
    pub connections: u32,
    pub language: Language,
    /// Minimizing hides the window in the tray.
    pub minimize_to_tray: bool,
    /// Offer file links and magnets copied anywhere.
    pub watch_clipboard: bool,
    /// Where the window was when Flood last closed.
    pub window: Option<WindowState>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: dirs::download_dir().unwrap_or_else(|| PathBuf::from(".")).join("Flood"),
            ask_on_add: true,
            download_limit_kib: 0,
            upload_limit_kib: 0,
            peer_limit: DEFAULT_PEER_LIMIT,
            connections: DEFAULT_CONNECTIONS,
            language: Language::System,
            minimize_to_tray: true,
            watch_clipboard: true,
            window: None,
        }
    }
}

/// Where Flood keeps its own files: settings, session and DHT state.
pub fn data_dir() -> PathBuf {
    dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")).join("Flood")
}

fn path() -> PathBuf {
    data_dir().join("settings.json")
}

impl Settings {
    pub fn load() -> Self {
        std::fs::read(path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir())?;
        // Write then rename, so a crash mid-write can't leave a truncated file.
        let tmp = path().with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, path())
    }
}
