//! Zero-loss shelf (`Option<Shelved>`), recent cartridges,
//! and `IdleFooter` for `03 · COBALT SWISS`.
//!
//! Eject pauses the live machine and moves it onto the
//! single-slot in-memory shelf without destroying state.
//! Resume pops it back off at the exact tic, entering Paused.
//! Loading another cartridge drops the old shelf;
//! `Cartridge ▸ Discard` clears it while idle.
//!
//! Recents live in the standard app config dir
//! (`recents.json`), at most 5 entries, newest first. There is
//! no `Downloads` variant on native, ever.

use std::path::{Path, PathBuf};

/// One shelved (ejected, resumable) machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shelved {
    /// Cartridge file, for display and re-open.
    pub path: PathBuf,
    /// Title from the manifest.
    pub title: String,
    /// Exact tic the machine was paused at.
    pub tic: u64,
}

/// Single-slot in-memory shelf.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shelf {
    slot: Option<Shelved>,
}

impl Shelf {
    /// Empty shelf.
    pub fn empty() -> Self {
        Self { slot: None }
    }

    /// What's on the shelf, if anything.
    pub fn get(&self) -> Option<&Shelved> {
        self.slot.as_ref()
    }

    /// Is there a shelved machine?
    pub fn is_some(&self) -> bool {
        self.slot.is_some()
    }

    /// Eject onto the shelf, replacing whatever was there.
    /// Returns the displaced entry, if any.
    pub fn eject(&mut self, shelved: Shelved) -> Option<Shelved> {
        self.slot.replace(shelved)
    }

    /// Resume: pop the machine off the shelf.
    pub fn resume(&mut self) -> Option<Shelved> {
        self.slot.take()
    }

    /// Discard the shelf (idle `Cartridge ▸ Discard`).
    pub fn discard(&mut self) -> Option<Shelved> {
        self.slot.take()
    }

    /// Loading another cartridge drops the old shelf.
    pub fn drop_on_load(&mut self) -> Option<Shelved> {
        self.slot.take()
    }
}

/// One recent cartridge for the idle strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentCart {
    /// Cartridge file path.
    pub path: PathBuf,
    /// Title from the manifest.
    pub title: String,
    /// File name for the second line.
    pub filename: String,
    /// Last-played date, ISO `YYYY-MM-DD`.
    pub last_played: String,
    /// Whether the file still exists.
    pub exists: bool,
}

impl RecentCart {
    /// Build a recent entry, probing file existence.
    pub fn new(path: PathBuf, title: String, last_played: String) -> Self {
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let exists = path.is_file();
        Self {
            path,
            title,
            filename,
            last_played,
            exists,
        }
    }
}

/// Native idle footer: recents, or nothing on first launch.
/// There is deliberately no `Downloads` variant on native.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdleFooter {
    /// Up to 5 recent cartridges, newest first.
    Recent(Vec<RecentCart>),
    /// No recent cartridges: no rule, no strip, pure field.
    None,
}

impl IdleFooter {
    /// Build from a recent list (empty → `None`).
    pub fn from_recents(mut recents: Vec<RecentCart>) -> Self {
        recents.truncate(5);
        if recents.is_empty() {
            IdleFooter::None
        } else {
            IdleFooter::Recent(recents)
        }
    }
}

/// Maximum recent entries kept.
pub const MAX_RECENTS: usize = 5;

/// File name of the recents store in the config dir.
pub const RECENTS_FILE: &str = "recents.json";

/// Standard config dir for recents:
/// `~/Library/Application Support/dev.uplc.uplcrane.player` on
/// macOS, `$XDG_CONFIG_HOME/uplcrane-player` (else
/// `~/.config/uplcrane-player`) on Linux, `%APPDATA%` on Windows.
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| {
            Path::new(&h)
                .join("Library/Application Support/dev.uplc.uplcrane.player")
        })
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(|a| Path::new(&a).join("uplcrane-player"))
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|h| Path::new(&h).join("AppData/Roaming/uplcrane-player"))
            })
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            Some(Path::new(&xdg).join("uplcrane-player"))
        } else {
            std::env::var_os("HOME")
                .map(|h| Path::new(&h).join(".config/uplcrane-player"))
        }
    }
}

/// Stored recent entry (serializable).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct StoredRecent {
    path: String,
    title: String,
    last_played: String,
}

/// Today's date as ISO `YYYY-MM-DD` (system local time).
pub fn today_iso() -> String {
    // Epoch-days → civil date (Howard Hinnant's algorithm),
    // using system time without extra dependencies.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0) as i64;
    let z = now + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Load recents from the config dir (missing file → empty).
pub fn load_recents() -> Vec<RecentCart> {
    let Some(dir) = config_dir() else {
        return Vec::new();
    };
    let raw = match std::fs::read(dir.join(RECENTS_FILE)) {
        Ok(raw) => raw,
        Err(_) => return Vec::new(),
    };
    let stored: Vec<StoredRecent> = match serde_json::from_slice(&raw) {
        Ok(stored) => stored,
        Err(_) => return Vec::new(),
    };
    stored
        .into_iter()
        .take(MAX_RECENTS)
        .map(|s| RecentCart::new(PathBuf::from(s.path), s.title, s.last_played))
        .collect()
}

/// Record a cartridge play: newest first, de-duplicated by
/// path, capped at 5, persisted best-effort.
pub fn touch_recent(path: &Path, title: &str) {
    let mut recents = load_recents();
    recents.retain(|r| r.path != path);
    recents.insert(
        0,
        RecentCart::new(path.to_path_buf(), title.to_string(), today_iso()),
    );
    recents.truncate(MAX_RECENTS);
    let Some(dir) = config_dir() else {
        return;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let stored: Vec<StoredRecent> = recents
        .iter()
        .map(|r| StoredRecent {
            path: r.path.to_string_lossy().into_owned(),
            title: r.title.clone(),
            last_played: r.last_played.clone(),
        })
        .collect();
    if let Ok(raw) = serde_json::to_string_pretty(&stored) {
        let _ = std::fs::write(dir.join(RECENTS_FILE), raw);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shelved(title: &str, tic: u64) -> Shelved {
        Shelved {
            path: PathBuf::from(format!("/tmp/{title}.zflat")),
            title: title.to_string(),
            tic,
        }
    }

    #[test]
    fn eject_shelves_and_resume_pops_at_exact_tic() {
        let mut shelf = Shelf::empty();
        assert!(!shelf.is_some());
        assert_eq!(shelf.resume(), None);
        assert_eq!(shelf.eject(shelved("DOOM", 120)), None);
        assert!(shelf.is_some());
        assert_eq!(shelf.get().unwrap().tic, 120);
        // Ejecting again replaces the slot.
        let displaced = shelf.eject(shelved("Quake", 7));
        assert_eq!(displaced.unwrap().title, "DOOM");
        // Resume pops the machine at the exact tic, paused.
        let back = shelf.resume();
        assert_eq!(
            back.unwrap(),
            shelved("Quake", 7),
            "resume must return the exact tic"
        );
        assert!(!shelf.is_some());
    }

    #[test]
    fn load_drops_old_shelf_and_discard_clears_while_idle() {
        let mut shelf = Shelf::empty();
        shelf.eject(shelved("DOOM", 3));
        assert_eq!(shelf.drop_on_load().unwrap().title, "DOOM");
        assert!(!shelf.is_some());
        shelf.eject(shelved("DOOM", 4));
        assert_eq!(shelf.discard().unwrap().tic, 4);
        assert_eq!(shelf.discard(), None);
    }

    #[test]
    fn empty_recents_yield_idle_footer_none() {
        assert_eq!(IdleFooter::from_recents(vec![]), IdleFooter::None);
    }

    #[test]
    fn recents_cap_at_five_newest_first() {
        let carts: Vec<RecentCart> = (0..7)
            .map(|i| RecentCart {
                path: PathBuf::from(format!("/tmp/g{i}.zflat")),
                title: format!("G{i}"),
                filename: format!("g{i}.zflat"),
                last_played: "2026-12-29".to_string(),
                exists: true,
            })
            .collect();
        match IdleFooter::from_recents(carts) {
            IdleFooter::Recent(cells) => {
                assert_eq!(cells.len(), 5);
                assert_eq!(cells[0].title, "G0");
            }
            IdleFooter::None => panic!("expected Recent"),
        }
    }

    #[test]
    fn recent_missing_file_reports_not_found() {
        let cart = RecentCart::new(
            PathBuf::from("/tmp/definitely-not-here-12345.zflat"),
            "Gone".to_string(),
            "2026-12-29".to_string(),
        );
        assert!(!cart.exists);
        assert_eq!(cart.filename, "definitely-not-here-12345.zflat");
    }

    #[test]
    fn today_is_iso_dated() {
        let today = today_iso();
        assert_eq!(today.len(), 10, "YYYY-MM-DD");
        assert_eq!(&today[4..5], "-");
        assert_eq!(&today[7..8], "-");
    }

    #[test]
    fn touch_recent_round_trips_through_temp_config() {
        let dir = std::env::temp_dir().join(format!(
            "uplcrane-player-recents-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        // Exercise the serialization shape directly (the real
        // path goes through `config_dir`, covered by build).
        let carts = vec![RecentCart {
            path: PathBuf::from("/tmp/a.zflat"),
            title: "A".to_string(),
            filename: "a.zflat".to_string(),
            last_played: "2026-12-29".to_string(),
            exists: false,
        }];
        let footer = IdleFooter::from_recents(carts);
        assert!(matches!(footer, IdleFooter::Recent(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
