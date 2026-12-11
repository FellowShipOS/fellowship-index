//! What Settings → Privacy → File search chooses, in
//! `~/.config/fellowship/file-search.json`, and what the service remembers
//! for itself in `~/.local/state/fellowship-index/state.json`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Folders left out by name wherever they are: build output and the like,
/// which change without end and are rarely searched for.
pub const LEAVE_OUT: [&str; 6] = ["target", "node_modules", "__pycache__", "venv", ".venv", "lost+found"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// File search: names, folders, type, size and dates.
    pub enabled: bool,
    /// File details (stage 2). Kept, not used yet.
    pub details: bool,
    /// Sensitive information (stage 2): photo places, download addresses,
    /// text inside documents. Kept, not used yet.
    pub sensitive: bool,
    /// The folders indexed. Empty means the home folder.
    pub folders: Vec<PathBuf>,
    /// Folder names left out wherever they are.
    pub leave_out_names: Vec<String>,
    /// Folders left out by place.
    pub leave_out: Vec<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            enabled: true,
            details: true,
            sensitive: false,
            folders: Vec::new(),
            leave_out_names: LEAVE_OUT.iter().map(|s| s.to_string()).collect(),
            leave_out: Vec::new(),
        }
    }
}

impl Settings {
    pub fn path() -> PathBuf {
        config_home().join("fellowship/file-search.json")
    }

    /// The file's settings, or the defaults if there's none or it can't be read.
    pub fn load(from: &Path) -> Settings {
        std::fs::read(from).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, to: &Path) -> std::io::Result<()> {
        write_private(to, &serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)
    }

    pub fn roots(&self) -> Vec<PathBuf> {
        if self.folders.is_empty() { vec![home()] } else { self.folders.clone() }
    }

    pub fn left_out(&self, dir: &Path) -> bool {
        let named = dir.file_name().is_some_and(|n| self.leave_out_names.iter().any(|x| n == x.as_str()));
        named || self.leave_out.iter().any(|p| dir == p)
    }
}

/// What the service keeps between runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Kept {
    /// Stopped by the battery rule, and not yet above 35% since.
    pub battery_stopped: bool,
    /// Paused from Settings.
    pub paused: bool,
    /// Rebuilt on its own because the index was damaged: once is allowed.
    pub automatic_rebuilds: u32,
}

impl Kept {
    pub fn path() -> PathBuf {
        state_home().join("fellowship-index/state.json")
    }
    pub fn load(from: &Path) -> Kept {
        std::fs::read(from).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
    pub fn save(&self, to: &Path) {
        if let Ok(b) = serde_json::to_vec(self) {
            let _ = write_private(to, &b);
        }
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}
fn xdg(var: &str, below_home: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(below_home))
}
pub fn config_home() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
}
pub fn state_home() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state")
}
pub fn cache_home() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache")
}

/// Make the folder only its owner can open.
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Replaced whole, readable only by its owner.
fn write_private(to: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = to.parent() {
        private_dir(dir)?;
    }
    let tmp = to.with_extension("new");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(tmp, to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_leaving_out() {
        let s = Settings::default();
        assert!(s.enabled && s.details && !s.sensitive);
        assert!(s.left_out(Path::new("/h/code/target")));
        assert!(!s.left_out(Path::new("/h/code/targets")));
        let s = Settings { leave_out: vec!["/h/Big".into()], ..Settings::default() };
        assert!(s.left_out(Path::new("/h/Big")) && !s.left_out(Path::new("/h/Big/x")));
    }

    #[test]
    fn unknown_or_missing_fields_keep_defaults() {
        let s: Settings = serde_json::from_str(r#"{"sensitive":true,"later":1}"#).unwrap();
        assert!(s.enabled && s.sensitive);
    }
}
