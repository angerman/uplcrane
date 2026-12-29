//! Unified `.zflat` + raw `.flat` cartridge loading, sibling
//! asset discovery, and ABI auto-detection.
//!
//! Detection honors `.zflat` manifest hints (`abi`, `keymap`,
//! dimensions, clock, `asset_addr`, `mem_mib`, `title`) first,
//! then asset-extension and program-filename heuristics. The
//! runtime refines the kind again after guest init by probing
//! guest memory (see [`probe_snapshot`] / [`has_ra_state`]).

use std::fmt;
use std::path::{Path, PathBuf};

use crate::zflat::{self, LoadedZflat, ZflatManifest};

/// Default guest linear-memory offset of the asset blob (16 MiB).
pub const ASSET_PTR: usize = 16 * 1024 * 1024;
/// Standard input arena offset (15 MiB): Descent 12-byte records
/// in 16-byte slots, Clay Fighter `cf_input_arena_t`.
pub const INPUT_ARENA_PTR: usize = 0x00F0_0000;
/// Default guest linear memory size (64 MiB).
pub const MIN_MEM_BYTES: usize = 64 * 1024 * 1024;
/// Hard ceiling on guest linear memory allocation (1 GiB).
pub const MAX_GUEST_MEM_BYTES: usize = 1024 * 1024 * 1024;

/// Asset file extensions the player can attach to a cartridge
/// (case-insensitive, optionally followed by `.gz`).
pub const ASSET_EXTENSIONS: [&str; 8] = [
    ".wad", ".dhb1", ".sfc", ".smc", ".pak", ".pk3", ".mix", ".grf",
];

/// Guest ABI family of a cartridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CartridgeKind {
    /// DOOM PureDOOM guest: 320x200 RGBA, 35 Hz, WAD asset,
    /// `key_down`/`key_up` with `doom_key_t` values, 2048-byte
    /// s16 stereo audio @ 11025 Hz per tic.
    Doom,
    /// LakeSnes guest: 256x224 RGBA, 60 Hz, `.sfc`/`.smc` ROM,
    /// 12-bit joypad via `key_down`/`key_up` or
    /// `net_tick(tic, p1, p2)`, 534 stereo s16 frames @ 32040 Hz.
    Snes,
    /// Descent guest: 320x200 RGBA, 35 Hz, `.dhb1` asset,
    /// 12-byte input records in 16-byte arena slots at
    /// [`INPUT_ARENA_PTR`], plus `key_down`/`key_up`.
    Descent,
    /// Red Alert (Vanilla-Conquer) guest: 320x200 RGBA, 30 Hz
    /// pacing, asset optional (0-byte asset runs the built-in
    /// skirmish), `RAST` state blob at `fb_ptr + 256000`.
    RedAlert,
    /// Pure-simulation guest whose `fb_info` points at a
    /// non-RGBA state record (Clay Fighter `CFSN`, qagame
    /// `Q3GA`). Ticks and hashes are real; pixels are not drawn.
    StateSnapshot,
    /// Unknown pixel guest with explicit frame dimensions.
    GenericPixel { width: u32, height: u32 },
}

impl CartridgeKind {
    /// Short stable label for telemetry and inspector display.
    pub fn as_str(&self) -> &'static str {
        match self {
            CartridgeKind::Doom => "doom",
            CartridgeKind::Snes => "snes",
            CartridgeKind::Descent => "descent",
            CartridgeKind::RedAlert => "redalert",
            CartridgeKind::StateSnapshot => "state_snapshot",
            CartridgeKind::GenericPixel { .. } => "generic",
        }
    }

    /// Default framebuffer width for this kind.
    pub fn default_width(&self) -> u32 {
        match self {
            CartridgeKind::Snes => 256,
            _ => 320,
        }
    }

    /// Default framebuffer height for this kind.
    pub fn default_height(&self) -> u32 {
        match self {
            CartridgeKind::Snes => 224,
            _ => 200,
        }
    }

    /// Default tic rate (Hz) for this kind.
    pub fn default_clock_hz(&self) -> u32 {
        match self {
            CartridgeKind::Snes => 60,
            CartridgeKind::RedAlert | CartridgeKind::StateSnapshot => 30,
            _ => 35,
        }
    }

    /// Extensions of the asset this kind cannot run without,
    /// or `None` when the asset is optional.
    pub fn required_asset_extensions(&self) -> Option<&'static [&'static str]> {
        match self {
            CartridgeKind::Doom => Some(&[".wad", ".wad.gz"]),
            CartridgeKind::Snes => Some(&[".sfc", ".smc"]),
            CartridgeKind::Descent => Some(&[".dhb1", ".dhb1.gz"]),
            _ => None,
        }
    }

    /// Whether this kind needs an asset to boot.
    pub fn requires_asset(&self) -> bool {
        self.required_asset_extensions().is_some()
    }
}

impl fmt::Display for CartridgeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CartridgeKind::GenericPixel { width, height } => {
                write!(f, "generic {width}x{height}")
            }
            other => write!(f, "{}", other.as_str()),
        }
    }
}

/// Structured cartridge loading failure. `AssetRequired` lets
/// the UI show an inline asset picker instead of a dead error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    AssetRequired {
        kind: CartridgeKind,
        expected_extensions: Vec<String>,
    },
    Invalid(String),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::AssetRequired {
                kind,
                expected_extensions,
            } => write!(
                f,
                "{kind} cartridge requires an asset pack ({})",
                expected_extensions.join(", ")
            ),
            LoadError::Invalid(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for LoadError {}

impl From<String> for LoadError {
    fn from(msg: String) -> Self {
        LoadError::Invalid(msg)
    }
}

/// Result of loading a cartridge.
pub type LoadResult<T> = Result<T, LoadError>;

/// Where a cartridge was loaded from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CartridgeSource {
    /// `.zflat` archive (by extension or ZIP magic `PK\x03\x04`).
    Zflat {
        path: PathBuf,
        asset_override: Option<PathBuf>,
    },
    /// Raw `.flat` program with a sibling/override asset.
    RawFlat {
        flat_path: PathBuf,
        asset_path: Option<PathBuf>,
    },
}

impl CartridgeSource {
    /// Classify `path` by extension or, failing that, ZIP magic.
    pub fn detect(path: &Path) -> Result<Self, String> {
        let is_zflat_ext = path
            .extension()
            .map(|e| e.to_string_lossy().eq_ignore_ascii_case("zflat"))
            .unwrap_or(false);
        if is_zflat_ext {
            return Ok(CartridgeSource::Zflat {
                path: path.to_path_buf(),
                asset_override: None,
            });
        }
        if let Ok(mut file) = std::fs::File::open(path) {
            use std::io::Read;
            let mut magic = [0u8; 4];
            if file.read_exact(&mut magic).is_ok() && &magic == b"PK\x03\x04" {
                return Ok(CartridgeSource::Zflat {
                    path: path.to_path_buf(),
                    asset_override: None,
                });
            }
        }
        Ok(CartridgeSource::RawFlat {
            flat_path: path.to_path_buf(),
            asset_path: None,
        })
    }

    /// The filesystem path the user pointed at.
    pub fn path(&self) -> &Path {
        match self {
            CartridgeSource::Zflat { path, .. } => path,
            CartridgeSource::RawFlat { flat_path, .. } => flat_path,
        }
    }
}

/// True when `path` names a supported asset pack (extension
/// check, `.gz` variants included). Used for drag-and-drop and
/// file-picker classification.
pub fn is_asset_path(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let stem = name.strip_suffix(".gz").unwrap_or(&name);
    ASSET_EXTENSIONS.iter().any(|ext| stem.ends_with(ext))
}

/// True when `path` names a loadable cartridge (`.zflat` or
/// `.flat` by extension).
pub fn is_cartridge_path(path: &Path) -> bool {
    path.extension()
        .map(|e| {
            e.to_string_lossy().eq_ignore_ascii_case("zflat")
                || e.to_string_lossy().eq_ignore_ascii_case("flat")
        })
        .unwrap_or(false)
}

/// Read an asset file, transparently gunzipping `.gz` payloads
/// (by suffix or gzip magic) in memory.
pub fn load_asset_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let label = format!("asset '{}'", path.display());
    let raw = zflat::read_file_capped(path, zflat::MAX_ASSET_BYTES as usize, &label)?;
    asset_bytes_from(&path.to_string_lossy(), &raw, path)
}

fn asset_bytes_from(name: &str, raw: &[u8], display: &Path) -> Result<Vec<u8>, String> {
    let gzipped = name.to_ascii_lowercase().ends_with(".gz") || zflat::has_gzip_magic(raw);
    if gzipped {
        zflat::gunzip_capped(raw, &format!("asset '{}'", display.display()))
    } else {
        if raw.len() as u64 > zflat::MAX_ASSET_BYTES {
            return Err(format!(
                "asset '{}' exceeds the {}-byte size limit",
                display.display(),
                zflat::MAX_ASSET_BYTES
            ));
        }
        Ok(raw.to_vec())
    }
}

/// Guest linear memory size for a cartridge: at least
/// [`MIN_MEM_BYTES`] (or `mem_mib`), and at least
/// `asset_addr + asset_len + 16 MiB` rounded up to a 16 MiB
/// multiple so the asset plus working headroom always fits.
pub fn effective_mem_bytes(
    mem_mib: Option<usize>,
    asset_addr: usize,
    asset_len: usize,
) -> usize {
    // Legacy infallible wrapper; new code must use
    // `checked_mem_bytes` and fail closed on overflow.
    checked_mem_bytes(mem_mib, asset_addr, asset_len).unwrap_or(MAX_GUEST_MEM_BYTES)
}

/// Checked guest memory size: at least [`MIN_MEM_BYTES`] (or
/// `mem_mib`), and at least `asset_addr + asset_len + 16 MiB`
/// rounded up to a 16 MiB multiple. Any overflow, or a result
/// above [`MAX_GUEST_MEM_BYTES`], is an error.
pub fn checked_mem_bytes(
    mem_mib: Option<usize>,
    asset_addr: usize,
    asset_len: usize,
) -> Result<usize, String> {
    const MIB: usize = 1024 * 1024;
    const GRANULE: usize = 16 * MIB;
    let base = match mem_mib {
        Some(m) => m.checked_mul(MIB).ok_or_else(|| {
            format!("mem_mib {m} overflows guest memory size calculation")
        })?,
        None => MIN_MEM_BYTES,
    }
    .max(MIN_MEM_BYTES);
    let asset_end = asset_addr.checked_add(asset_len).ok_or_else(|| {
        format!("asset_addr {asset_addr} plus asset length {asset_len} overflows")
    })?;
    let needed = asset_end
        .checked_add(GRANULE)
        .ok_or_else(|| "asset end plus 16 MiB headroom overflows guest memory size".to_string())?;
    let rem = needed % GRANULE;
    let rounded = if rem == 0 {
        needed
    } else {
        needed
            .checked_add(GRANULE - rem)
            .ok_or_else(|| "rounding guest memory size up overflows".to_string())?
    };
    let result = base.max(rounded);
    if result > MAX_GUEST_MEM_BYTES {
        return Err(format!(
            "guest memory {result} bytes exceeds the {MAX_GUEST_MEM_BYTES}-byte (1 GiB) ceiling"
        ));
    }
    if asset_end > result {
        return Err(format!(
            "asset end {asset_end} exceeds guest memory size {result}"
        ));
    }
    Ok(result)
}

fn kind_from_abi(abi: &str) -> Option<CartridgeKind> {
    Some(match abi {
        "doom_guest_v1" => CartridgeKind::Doom,
        "snes_guest_v1" => CartridgeKind::Snes,
        "descent_guest_v1" => CartridgeKind::Descent,
        "ra_guest_v1" => CartridgeKind::RedAlert,
        "state_snapshot_v1" => CartridgeKind::StateSnapshot,
        "generic" => CartridgeKind::GenericPixel {
            width: 320,
            height: 200,
        },
        _ => return None,
    })
}

fn kind_from_keymap(keymap: &str) -> Option<CartridgeKind> {
    Some(match keymap {
        "doom" => CartridgeKind::Doom,
        "snes" => CartridgeKind::Snes,
        "descent" => CartridgeKind::Descent,
        "redalert" => CartridgeKind::RedAlert,
        "clayfighter" => CartridgeKind::StateSnapshot,
        _ => return None,
    })
}

/// Kind from an asset file/entry name extension.
pub fn kind_from_asset_name(name: &str) -> Option<CartridgeKind> {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".gz").unwrap_or(&lower);
    if stem.ends_with(".wad") {
        Some(CartridgeKind::Doom)
    } else if stem.ends_with(".sfc") || stem.ends_with(".smc") {
        Some(CartridgeKind::Snes)
    } else if stem.ends_with(".dhb1") {
        Some(CartridgeKind::Descent)
    } else {
        None
    }
}

/// Kind from a program file name (raw `.flat` heuristic).
pub fn kind_from_program_name(name: &str) -> Option<CartridgeKind> {
    let lower = name.to_ascii_lowercase();
    if lower.contains("clayfighter")
        || lower.contains("qagame")
        || lower.contains("q3")
    {
        Some(CartridgeKind::StateSnapshot)
    } else if lower.contains("ra_guest") || lower.contains("redalert") || lower.contains("red_alert") {
        Some(CartridgeKind::RedAlert)
    } else if lower.contains("snes") {
        Some(CartridgeKind::Snes)
    } else if lower.contains("descent") || lower.contains("d1_") || lower.contains("d2_") {
        Some(CartridgeKind::Descent)
    } else if lower.contains("doom") {
        Some(CartridgeKind::Doom)
    } else {
        None
    }
}

/// Pre-init kind detection: manifest `abi`, then manifest
/// `keymap`, then asset extension, then program name, then
/// generic 320x200.
pub fn detect_kind(
    manifest: Option<&ZflatManifest>,
    program_name: &str,
    asset_name: Option<&str>,
) -> CartridgeKind {
    if let Some(m) = manifest {
        if let Some(abi) = &m.abi {
            if let Some(kind) = kind_from_abi(abi) {
                return kind;
            }
        }
        if let Some(keymap) = &m.keymap {
            if let Some(kind) = kind_from_keymap(keymap) {
                return kind;
            }
        }
    }
    if let Some(asset) = asset_name {
        if let Some(kind) = kind_from_asset_name(asset) {
            return kind;
        }
    }
    if let Some(kind) = kind_from_program_name(program_name) {
        return kind;
    }
    CartridgeKind::GenericPixel {
        width: 320,
        height: 200,
    }
}

/// Preferred sibling asset file names per kind, in priority
/// order (matched case-insensitively).
pub fn preferred_asset_names(kind: CartridgeKind) -> &'static [&'static str] {
    match kind {
        CartridgeKind::Doom => &[
            "DOOM1.WAD",
            "doom.wad",
            "freedoom1.wad",
            "freedoom1.wad.gz",
            "DOOM.WAD",
            "doom.wad.gz",
            "doom2.wad",
        ],
        CartridgeKind::Snes => &["flappy_cooper.sfc", "flappy_lambda.sfc"],
        CartridgeKind::Descent => &["d1.dhb1", "d1.dhb1.gz", "d2.dhb1", "d2.dhb1.gz"],
        _ => &[],
    }
}

fn asset_extension_rank(name: &str, kind: CartridgeKind) -> Option<usize> {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".gz").unwrap_or(&lower);
    let rank = |exts: &[&str]| exts.iter().position(|e| stem.ends_with(e));
    match kind {
        CartridgeKind::Doom => rank(&[".wad"]),
        CartridgeKind::Snes => rank(&[".sfc", ".smc"]),
        CartridgeKind::Descent => rank(&[".dhb1"]),
        _ => None,
    }
}

/// Search the directories around `flat_path` (same directory,
/// `assets/`, `../assets`, `games/`, `../games`, and the
/// current directory variants) for the asset `kind` needs.
pub fn discover_sibling_asset(flat_path: &Path, kind: CartridgeKind) -> Option<PathBuf> {
    if !kind.requires_asset() {
        return None;
    }
    let base_dir = flat_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut dirs: Vec<PathBuf> = vec![
        base_dir.clone(),
        base_dir.join("assets"),
        base_dir.join("games"),
    ];
    if let Some(parent) = base_dir.parent() {
        dirs.push(parent.join("assets"));
        dirs.push(parent.join("games"));
    }
    dirs.dedup();

    let names = preferred_asset_names(kind);
    for dir in &dirs {
        for name in names {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            let entries: Vec<_> = entries.flatten().collect();
            for name in names {
                for entry in &entries {
                    if entry.file_name().to_string_lossy().eq_ignore_ascii_case(name)
                        && entry.path().is_file()
                    {
                        return Some(entry.path());
                    }
                }
            }
            // Any file with the right extension, lowest rank first.
            let mut best: Option<(usize, PathBuf)> = None;
            for entry in &entries {
                let file_name = entry.file_name().to_string_lossy().into_owned();
                if let Some(r) = asset_extension_rank(&file_name, kind) {
                    if entry.path().is_file()
                        && best.as_ref().map(|(br, _)| r < *br).unwrap_or(true)
                    {
                        best = Some((r, entry.path()));
                    }
                }
            }
            if let Some((_, p)) = best {
                return Some(p);
            }
        }
    }
    None
}

/// A fully resolved cartridge ready to boot: program bytes,
/// asset bytes (already gunzipped when needed), and every
/// manifest/heuristic parameter the runtime needs. Kept intact
/// so replay verification and recording resets can rebuild a
/// byte-identical guest from tic 0.
#[derive(Debug, Clone)]
pub struct ResolvedCartridge {
    pub source_path: PathBuf,
    /// `".zflat"` or `".flat"`.
    pub source_format: &'static str,
    pub title: String,
    pub program_name: String,
    pub program_bytes: Vec<u8>,
    pub flat_sha256: String,
    pub asset_bytes: Vec<u8>,
    pub asset_name: Option<String>,
    pub asset_addr: usize,
    pub mem_bytes: usize,
    pub width: u32,
    pub height: u32,
    pub clock_hz: u32,
    pub keymap: String,
    pub abi_hint: Option<String>,
    /// Pre-init detected kind; the runtime may refine it after
    /// probing guest memory.
    pub kind: CartridgeKind,
    pub manifest: Option<ZflatManifest>,
}

impl ResolvedCartridge {
    /// Expected RGBA framebuffer size in bytes for pixel kinds.
    pub fn frame_bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

fn title_for(program_name: &str, manifest: Option<&ZflatManifest>) -> String {
    if let Some(title) = manifest.and_then(|m| m.title.clone()) {
        return title;
    }
    let stem = Path::new(program_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let words: Vec<String> = stem
        .split(['_', '-', '.'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => {
                    first.to_ascii_uppercase().to_string() + &chars.as_str().to_ascii_lowercase()
                }
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        "UPLC Cartridge".to_string()
    } else {
        words.join(" ")
    }
}

/// The built-in Red Alert skirmish orders asset (seed `0xC0FFEE`,
/// scenario 0, six scripted lockstep orders), byte-identical to
/// the ra-arcade host's `build_asset`. Used when a Red Alert
/// cartridge carries no asset file of its own.
pub fn ra_scripted_asset() -> Vec<u8> {
    fn cell_lepton(c: i32) -> i32 {
        c * 256 + 128
    }
    // (player, type, unit_mask, target_x, target_y)
    let orders: [(i32, i32, u32, i32, i32); 6] = [
        (0, 2, (1 << 6) | (1 << 7), cell_lepton(48), cell_lepton(48)),
        (0, 1, (1 << 8) | (1 << 9), cell_lepton(40), cell_lepton(47)),
        (0, 4, 1 << 5, cell_lepton(18), cell_lepton(44)),
        (1, 2, (1 << 16) | (1 << 17), cell_lepton(48), cell_lepton(48)),
        (1, 4, 1 << 15, cell_lepton(78), cell_lepton(52)),
        (0, 5, 1 << 20, 0, 0),
    ];
    let mut buf = Vec::with_capacity(12 + orders.len() * 20);
    buf.extend_from_slice(&0x00C0_FEE_u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&(orders.len() as u32).to_le_bytes());
    for (player, ty, mask, tx, ty2) in orders {
        buf.extend_from_slice(&player.to_le_bytes());
        buf.extend_from_slice(&ty.to_le_bytes());
        buf.extend_from_slice(&mask.to_le_bytes());
        buf.extend_from_slice(&tx.to_le_bytes());
        buf.extend_from_slice(&ty2.to_le_bytes());
    }
    buf
}

/// Resolve any asset override file into `(display name, bytes)`.
fn override_asset(path: &Path) -> LoadResult<(String, Vec<u8>)> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| zflat::ungzipped_name(&path.to_string_lossy()));
    let bytes = load_asset_bytes(path).map_err(LoadError::Invalid)?;
    Ok((zflat::ungzipped_name(&name), bytes))
}

/// Load a `.zflat` or raw `.flat` cartridge at `path`, attaching
/// `asset_override` when given, else the embedded asset, else a
/// discovered sibling asset. Returns
/// [`LoadError::AssetRequired`] when a kind that needs an asset
/// has none from any source.
pub fn load_cartridge(
    path: &Path,
    asset_override: Option<&Path>,
) -> LoadResult<ResolvedCartridge> {
    let source = CartridgeSource::detect(path).map_err(LoadError::Invalid)?;
    let (source_format, program_name, program_bytes, manifest, embedded) =
        match &source {
            CartridgeSource::Zflat { path, .. } => {
                let loaded: LoadedZflat =
                    zflat::load_zflat(path).map_err(LoadError::Invalid)?;
                let embedded = loaded
                    .asset
                    .as_ref()
                    .map(|a| (a.name.clone(), a.bytes.clone()));
                (
                    ".zflat",
                    loaded.program_name.clone(),
                    loaded.program_bytes.clone(),
                    loaded.manifest.clone(),
                    embedded,
                )
            }
            CartridgeSource::RawFlat { flat_path, .. } => {
                let label = format!("program '{}'", flat_path.display());
                let bytes = zflat::read_file_capped(
                    flat_path,
                    zflat::MAX_PROGRAM_BYTES as usize,
                    &label,
                )
                .map_err(LoadError::Invalid)?;
                let name = flat_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "program.flat".to_string());
                (".flat", name, bytes, None, None)
            }
        };

    // First-pass kind (manifest/program name), then asset
    // resolution, then a second pass so an attached asset's
    // extension can refine the kind.
    let first_kind = detect_kind(manifest.as_ref(), &program_name, None);
    let (asset_name, mut asset_bytes): (Option<String>, Vec<u8>) =
        if let Some(override_path) = asset_override {
            let (name, bytes) = override_asset(override_path)?;
            (Some(name), bytes)
        } else if let Some((name, bytes)) = embedded {
            (Some(name), bytes)
        } else if let Some(found) = discover_sibling_asset(path, first_kind) {
            match override_asset(&found) {
                Ok((name, bytes)) => (Some(name), bytes),
                Err(_) => (None, Vec::new()),
            }
        } else {
            (None, Vec::new())
        };
    let kind = detect_kind(manifest.as_ref(), &program_name, asset_name.as_deref());

    if kind == CartridgeKind::RedAlert && asset_bytes.is_empty() {
        asset_bytes = ra_scripted_asset();
    }
    if kind.requires_asset() && asset_bytes.is_empty() {
        let expected = kind
            .required_asset_extensions()
            .unwrap_or(&[])
            .iter()
            .map(|s| s.to_string())
            .collect();
        return Err(LoadError::AssetRequired {
            kind,
            expected_extensions: expected,
        });
    }

    let asset_addr = manifest
        .as_ref()
        .and_then(|m| m.asset_addr)
        .unwrap_or(ASSET_PTR);
    let mem_bytes = checked_mem_bytes(
        manifest.as_ref().and_then(|m| m.mem_mib),
        asset_addr,
        asset_bytes.len(),
    )
    .map_err(LoadError::Invalid)?;
    let (width, height, clock_hz) = match kind {
        CartridgeKind::GenericPixel { width, height } => (width, height, 35),
        other => (other.default_width(), other.default_height(), other.default_clock_hz()),
    };
    let (width, height, clock_hz) = (
        manifest.as_ref().and_then(|m| m.width).unwrap_or(width),
        manifest.as_ref().and_then(|m| m.height).unwrap_or(height),
        manifest.as_ref().and_then(|m| m.clock_hz).unwrap_or(clock_hz),
    );
    let keymap = manifest
        .as_ref()
        .and_then(|m| m.keymap.clone())
        .unwrap_or_else(|| match kind {
            CartridgeKind::Doom => "doom".to_string(),
            CartridgeKind::Snes => "snes".to_string(),
            CartridgeKind::Descent => "descent".to_string(),
            CartridgeKind::RedAlert => "redalert".to_string(),
            CartridgeKind::StateSnapshot => "clayfighter".to_string(),
            CartridgeKind::GenericPixel { .. } => "default".to_string(),
        });
    let title = title_for(&program_name, manifest.as_ref());
    let flat_sha256 = zflat::sha256_hex(&program_bytes);

    Ok(ResolvedCartridge {
        source_path: path.to_path_buf(),
        source_format,
        title,
        program_name,
        program_bytes,
        flat_sha256,
        asset_bytes,
        asset_name,
        asset_addr,
        mem_bytes,
        width,
        height,
        clock_hz,
        keymap,
        abi_hint: manifest.as_ref().and_then(|m| m.abi.clone()),
        kind,
        manifest,
    })
}

/// Result of probing guest memory at an `fb_info` pointer for a
/// known non-RGBA state record.
#[derive(Debug, Clone)]
pub struct SnapshotProbe {
    /// Magic label: `"CFSN"` (Clay Fighter) or `"Q3GA"` (qagame).
    pub magic: String,
    /// Snapshot record length in bytes.
    pub size_bytes: usize,
    /// One-line parsed telemetry for status views.
    pub detail: String,
}

fn rd_u32(mem: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([
        mem.get(off).copied().unwrap_or(0),
        mem.get(off + 1).copied().unwrap_or(0),
        mem.get(off + 2).copied().unwrap_or(0),
        mem.get(off + 3).copied().unwrap_or(0),
    ])
}

fn rd_i32(mem: &[u8], off: usize) -> i32 {
    rd_u32(mem, off) as i32
}

/// Detect a Clay Fighter (`CFSN`) or qagame (`Q3GA`) snapshot
/// record at `fb_ptr`. Both the little-endian u32 magic value
/// and the literal ASCII bytes are accepted.
pub fn probe_snapshot(mem: &[u8], fb_ptr: usize) -> Option<SnapshotProbe> {
    let head = mem.get(fb_ptr..fb_ptr + 4)?;
    let magic_u32 = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    let is_cfsn = magic_u32 == 0x4346_534E || head == b"CFSN";
    let is_q3ga = magic_u32 == 0x5143_4741 || head == b"Q3GA" || head == b"Q3SN";
    let available = mem.len().saturating_sub(fb_ptr);
    if is_cfsn {
        let declared = rd_u32(mem, fb_ptr + 8) as usize;
        let size = if (16..=65536).contains(&declared) && declared <= available {
            declared
        } else {
            1616usize.min(available)
        };
        let detail = format!(
            "tic {} phase {} timer {} winner {} p1 hp {}/{} p2 hp {}/{}",
            rd_u32(mem, fb_ptr + 12),
            rd_i32(mem, fb_ptr + 20),
            rd_i32(mem, fb_ptr + 28),
            rd_i32(mem, fb_ptr + 36),
            rd_i32(mem, fb_ptr + 112 + 24),
            rd_i32(mem, fb_ptr + 112 + 8 * 4),
            rd_i32(mem, fb_ptr + 208 + 24),
            rd_i32(mem, fb_ptr + 208 + 8 * 4),
        );
        Some(SnapshotProbe {
            magic: "CFSN".to_string(),
            size_bytes: size,
            detail,
        })
    } else if is_q3ga {
        let entities = rd_u32(mem, fb_ptr + 20) as usize;
        let size = (64 + 4 * 64 + entities * 52).min(available);
        let detail = format!(
            "frame {} serverTime {} players {} entities {}",
            rd_u32(mem, fb_ptr + 8),
            rd_i32(mem, fb_ptr + 12),
            rd_u32(mem, fb_ptr + 16),
            entities,
        );
        Some(SnapshotProbe {
            magic: "Q3GA".to_string(),
            size_bytes: size,
            detail,
        })
    } else {
        None
    }
}

/// Snapshot record bytes at `fb_ptr` per a probe.
pub fn snapshot_bytes<'a>(mem: &'a [u8], fb_ptr: usize, probe: &SnapshotProbe) -> &'a [u8] {
    mem.get(fb_ptr..fb_ptr + probe.size_bytes)
        .unwrap_or(&[])
}

/// True when the Red Alert `RAST` state blob sits immediately
/// after the 320x200 RGBA framebuffer at `fb_ptr + 256000`.
pub fn has_ra_state(mem: &[u8], fb_ptr: usize) -> bool {
    mem.get(fb_ptr + 256_000..fb_ptr + 256_004) == Some(b"RAST")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_bytes_rounds_up_to_16mib_multiple() {
        assert_eq!(effective_mem_bytes(None, ASSET_PTR, 0), MIN_MEM_BYTES);
        assert_eq!(
            effective_mem_bytes(Some(32), ASSET_PTR, 0),
            MIN_MEM_BYTES
        );
        let big = effective_mem_bytes(None, ASSET_PTR, 64 * 1024 * 1024);
        assert_eq!(big % (16 * 1024 * 1024), 0);
        assert!(big >= ASSET_PTR + 64 * 1024 * 1024 + 16 * 1024 * 1024);
        assert_eq!(effective_mem_bytes(Some(128), ASSET_PTR, 0), 128 * 1024 * 1024);
    }

    #[test]
    fn checked_mem_bytes_rejects_overflow_and_oversize() {
        assert!(checked_mem_bytes(None, usize::MAX, 0).is_err());
        assert!(checked_mem_bytes(None, usize::MAX - 16, 0).is_err());
        assert!(checked_mem_bytes(None, usize::MAX - 16, 64).is_err());
        // 2 GiB via mem_mib and via asset_addr both exceed ceiling.
        assert!(checked_mem_bytes(Some(2048), ASSET_PTR, 0).is_err());
        assert!(checked_mem_bytes(None, 2 * 1024 * 1024 * 1024, 0).is_err());
        assert!(checked_mem_bytes(Some(usize::MAX), ASSET_PTR, 0).is_err());
        // Sane values still work exactly.
        assert_eq!(checked_mem_bytes(None, ASSET_PTR, 0).unwrap(), MIN_MEM_BYTES);
        assert_eq!(
            checked_mem_bytes(Some(128), ASSET_PTR, 0).unwrap(),
            128 * 1024 * 1024
        );
        assert_eq!(
            checked_mem_bytes(Some(1024), ASSET_PTR, 0).unwrap(),
            MAX_GUEST_MEM_BYTES
        );
    }

    #[test]
    fn kind_detection_precedence() {
        let manifest = ZflatManifest {
            format: "zflat/1".to_string(),
            title: None,
            abi: Some("snes_guest_v1".to_string()),
            program: "program.flat".to_string(),
            asset: None,
            asset_addr: None,
            mem_mib: None,
            width: None,
            height: None,
            clock_hz: None,
            keymap: Some("doom".to_string()),
            sha256: None,
        };
        // abi wins over keymap, asset ext, and program name.
        assert_eq!(
            detect_kind(Some(&manifest), "doom_guest.flat", Some("x.wad")),
            CartridgeKind::Snes
        );
        assert_eq!(
            detect_kind(None, "doom_guest.flat", Some("rom.sfc")),
            CartridgeKind::Snes
        );
        assert_eq!(
            detect_kind(None, "ra_guest_pure.flat", None),
            CartridgeKind::RedAlert
        );
        assert_eq!(
            detect_kind(None, "clayfighter_pure.flat", None),
            CartridgeKind::StateSnapshot
        );
        assert_eq!(
            detect_kind(None, "unknown.flat", Some("d1.dhb1.gz")),
            CartridgeKind::Descent
        );
    }

    #[test]
    fn ra_scripted_asset_layout() {
        let asset = ra_scripted_asset();
        assert_eq!(asset.len(), 12 + 6 * 20);
        assert_eq!(u32::from_le_bytes(asset[0..4].try_into().unwrap()), 0x00C0_FEE);
        assert_eq!(u32::from_le_bytes(asset[4..8].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(asset[8..12].try_into().unwrap()), 6);
    }

    #[test]
    fn snapshot_probe_reads_clayfighter_record() {
        let mut mem = vec![0u8; 4096];
        mem[1000..1004].copy_from_slice(&0x4346_534Eu32.to_le_bytes());
        mem[1008..1012].copy_from_slice(&1616u32.to_le_bytes());
        mem[1012..1016].copy_from_slice(&42u32.to_le_bytes());
        let probe = probe_snapshot(&mem, 1000).expect("CFSN probe");
        assert_eq!(probe.magic, "CFSN");
        assert_eq!(probe.size_bytes, 1616);
        assert!(probe.detail.contains("tic 42"), "detail: {}", probe.detail);
        assert!(probe_snapshot(&mem, 2000).is_none());
    }

    #[test]
    fn asset_and_cartridge_path_classification() {
        assert!(is_asset_path(Path::new("freedoom1.wad.gz")));
        assert!(is_asset_path(Path::new("ROM.SFC")));
        assert!(is_asset_path(Path::new("d1.dhb1")));
        assert!(!is_asset_path(Path::new("doom_guest.flat")));
        assert!(is_cartridge_path(Path::new("game.zflat")));
        assert!(is_cartridge_path(Path::new("game.flat")));
        assert!(!is_cartridge_path(Path::new("game.wad")));
    }
}
