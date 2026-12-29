//! `.zflat` v1 cartridge format: a standard ZIP archive holding
//! `manifest.json`, `program.flat`, and an optional embedded asset.
//! See `player/ZFLAT_SPEC.md` for the full specification.
//!
//! Loading is fail-closed: entry names and manifest paths are
//! validated against absolute/`..`/backslash traversal, every read
//! is capped with `Read::take`, and recorded SHA-256 digests are
//! verified against the stored ZIP entry bytes before use.

use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum accepted size of a decompressed `manifest.json`.
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
/// Maximum accepted size of the stored `program.flat` entry.
pub const MAX_PROGRAM_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum accepted size of a stored asset entry (and of its
/// gzip-decompressed form).
pub const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum accepted size of an entire `.zflat` archive file.
pub const MAX_ARCHIVE_BYTES: u64 = MAX_MANIFEST_BYTES + MAX_PROGRAM_BYTES + MAX_ASSET_BYTES;

/// The only manifest format this player reads and writes.
pub const ZFLAT_FORMAT: &str = "zflat/1";

/// Supported `keymap` values in `manifest.json`.
pub const KEYMAPS: [&str; 6] = ["doom", "descent", "snes", "redalert", "clayfighter", "default"];
/// Supported optional `abi` hint values in `manifest.json`.
pub const ABIS: [&str; 6] = [
    "doom_guest_v1",
    "snes_guest_v1",
    "descent_guest_v1",
    "ra_guest_v1",
    "state_snapshot_v1",
    "generic",
];

/// SHA-256 hex digests recorded in a manifest. Each is a 64-char
/// lower-case hex string over the stored entry bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZflatSha256 {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub program: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub asset: Option<String>,
}

/// Parsed `manifest.json`. Only `format` and `program` are
/// required; every other field defaults sensibly when omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZflatManifest {
    pub format: String,
    pub program: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub abi: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub asset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub asset_addr: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub mem_mib: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub clock_hz: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub keymap: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub sha256: Option<ZflatSha256>,
}

impl ZflatManifest {
    fn validate(&self) -> Result<(), String> {
        if self.format != ZFLAT_FORMAT {
            return Err(format!(
                "manifest format '{}' is not supported (expected '{ZFLAT_FORMAT}')",
                self.format
            ));
        }
        validate_rel_path(&self.program).map_err(|e| format!("manifest program path: {e}"))?;
        if let Some(asset) = &self.asset {
            validate_rel_path(asset).map_err(|e| format!("manifest asset path: {e}"))?;
        }
        if let Some(abi) = &self.abi {
            if !ABIS.contains(&abi.as_str()) {
                return Err(format!(
                    "unsupported manifest abi '{abi}' (expected one of {})",
                    ABIS.join(", ")
                ));
            }
        }
        if let Some(keymap) = &self.keymap {
            if !KEYMAPS.contains(&keymap.as_str()) {
                return Err(format!(
                    "unsupported manifest keymap '{keymap}' (expected one of {})",
                    KEYMAPS.join(", ")
                ));
            }
        }
        if let Some(w) = self.width {
            if w == 0 || w > 16384 {
                return Err(format!("manifest width {w} out of range (1..=16384)"));
            }
        }
        if let Some(h) = self.height {
            if h == 0 || h > 16384 {
                return Err(format!("manifest height {h} out of range (1..=16384)"));
            }
        }
        if let Some(hz) = self.clock_hz {
            if hz == 0 || hz > 1000 {
                return Err(format!("manifest clock_hz {hz} out of range (1..=1000)"));
            }
        }
        if let Some(mib) = self.mem_mib {
            if mib == 0 || mib > 4096 {
                return Err(format!("manifest mem_mib {mib} out of range (1..=4096)"));
            }
        }
        if let Some(sha) = &self.sha256 {
            if let Some(p) = &sha.program {
                validate_sha256_hex(p, "sha256.program")?;
            }
            if let Some(a) = &sha.asset {
                validate_sha256_hex(a, "sha256.asset")?;
            }
        }
        Ok(())
    }
}

/// Lower-case hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn validate_sha256_hex(s: &str, what: &str) -> Result<(), String> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "manifest {what} '{s}' is not a 64-char hex SHA-256 digest"
        ));
    }
    Ok(())
}

/// Reject absolute paths, `..` components, backslashes, and drive
/// prefixes in ZIP entry names and manifest paths.
pub fn validate_rel_path(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("path is empty".to_string());
    }
    if name.starts_with('/') {
        return Err(format!("absolute path '{name}' is not allowed"));
    }
    if name.contains('\\') {
        return Err(format!("path '{name}' contains a backslash"));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(format!("path '{name}' contains control characters"));
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return Err(format!("drive-prefixed path '{name}' is not allowed"));
    }
    for part in name.split('/') {
        if part == ".." {
            return Err(format!("path '{name}' contains a '..' component"));
        }
    }
    Ok(())
}

/// True when `name` carries the gzip magic `0x1f 0x8b`.
pub fn has_gzip_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b
}

/// Asset entry extensions whose presence identifies an embedded
/// game asset (optionally followed by `.gz`), in manifest-less
/// auto-detection.
fn is_supported_asset_entry(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".gz").unwrap_or(&lower);
    [".wad", ".dhb1", ".sfc", ".smc", ".pak", ".pk3", ".mix", ".grf"]
        .iter()
        .any(|ext| stem.ends_with(ext))
}

/// Read `path` into memory, failing before allocation when a
/// regular file exceeds `max_bytes` and while reading via
/// `Read::take(max_bytes + 1)` when it does not.
pub fn read_file_capped(path: &Path, max_bytes: usize, label: &str) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("failed to read {label} '{}': {e}", path.display()))?;
    if meta.is_file() && meta.len() > max_bytes as u64 {
        return Err(format!(
            "{label} '{}' exceeds the {max_bytes}-byte size limit",
            path.display()
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|e| format!("failed to read {label} '{}': {e}", path.display()))?;
    let mut out = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| format!("failed to read {label} '{}': {e}", path.display()))?;
    if out.len() > max_bytes {
        return Err(format!(
            "{label} '{}' exceeds the {max_bytes}-byte size limit",
            path.display()
        ));
    }
    Ok(out)
}

fn read_capped<R: Read>(reader: R, cap: u64, what: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    reader
        .take(cap + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("failed to read {what}: {e}"))?;
    if out.len() as u64 > cap {
        return Err(format!("{what} exceeds the {cap}-byte size limit"));
    }
    Ok(out)
}

/// Decompress gzip bytes in memory, capped at `MAX_ASSET_BYTES`.
pub fn gunzip_capped(bytes: &[u8], what: &str) -> Result<Vec<u8>, String> {
    let decoder = flate2::read::GzDecoder::new(Cursor::new(bytes));
    read_capped(decoder, MAX_ASSET_BYTES, what)
}

/// File name of a gzipped asset once decompressed (`x.wad.gz`
/// becomes `x.wad`); other names are returned unchanged.
pub fn ungzipped_name(name: &str) -> String {
    if name.to_ascii_lowercase().ends_with(".gz") {
        name[..name.len() - 3].to_string()
    } else {
        name.to_string()
    }
}

/// An embedded asset extracted from a `.zflat` archive:
/// `name` is the decompressed entry name, `bytes` the raw asset
/// bytes copied into guest linear memory.
#[derive(Debug, Clone)]
pub struct EmbeddedAsset {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// A `.zflat` archive opened and validated in memory.
#[derive(Debug, Clone)]
pub struct LoadedZflat {
    pub manifest: Option<ZflatManifest>,
    pub program_name: String,
    pub program_bytes: Vec<u8>,
    pub asset: Option<EmbeddedAsset>,
}

fn verify_digest(expected: &str, actual_bytes: &[u8], what: &str) -> Result<(), String> {
    let actual = sha256_hex(actual_bytes);
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(format!(
            "SHA-256 mismatch for {what}: manifest records {expected}, entry hashes to {actual}"
        ));
    }
    Ok(())
}

fn u16le(b: &[u8], off: usize) -> Option<u16> {
    b.get(off..off + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
}
fn u32le(b: &[u8], off: usize) -> Option<u32> {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
fn u64le(b: &[u8], off: usize) -> Option<u64> {
    b.get(off..off + 8)
        .map(|s| u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

/// Decode Info-ZIP Unicode Path extra field (header ID `0x7075`)
/// when version == 1 and the embedded CRC-32 matches `raw_name`.
fn effective_zip_entry_name<'a>(raw_name: &'a [u8], extra: &'a [u8]) -> &'a [u8] {
    let mut off = 0usize;
    while off + 4 <= extra.len() {
        let header_id = u16le(extra, off).unwrap_or(0);
        let data_len = usize::from(u16le(extra, off + 2).unwrap_or(0));
        let data_start = off + 4;
        let Some(data_end) = data_start.checked_add(data_len) else {
            break;
        };
        if data_end > extra.len() {
            break;
        }
        if header_id == 0x7075 && data_len >= 5 && extra[data_start] == 1 {
            let expected_crc = u32le(extra, data_start + 1).unwrap_or(0);
            let mut crc = flate2::Crc::new();
            crc.update(raw_name);
            if crc.sum() == expected_crc {
                return &extra[data_start + 5..data_end];
            }
        }
        off = data_end;
    }
    raw_name
}

/// Reject duplicate entry names (both raw and effective Info-ZIP
/// Unicode Path names) by walking the ZIP Central Directory
/// directly, returning the central-directory entry count so
/// callers can also verify `ZipArchive::len()` did not collapse
/// any entries. Supports standard EOCD and ZIP64 EOCD/locator.
fn reject_duplicate_zip_entries(bytes: &[u8]) -> Result<u64, String> {
    // Find the End Of Central Directory record (signature
    // 0x06054b50) scanning backwards from the end.
    let mut eocd: Option<usize> = None;
    if bytes.len() >= 22 {
        let mut pos = bytes.len() - 22;
        loop {
            if u32le(bytes, pos) == Some(0x0605_4b50) {
                let comment_len = u16le(bytes, pos + 20).unwrap_or(0) as usize;
                if pos + 22 + comment_len == bytes.len() {
                    eocd = Some(pos);
                    break;
                }
            }
            if pos == 0 {
                break;
            }
            pos -= 1;
        }
    }
    let eocd = eocd.ok_or_else(|| {
        "ZIP central directory not found (no end-of-directory record); refusing archive"
            .to_string()
    })?;
    let mut total_entries = u64::from(u16le(bytes, eocd + 10).unwrap_or(0));
    let mut cd_offset = u64::from(u32le(bytes, eocd + 16).unwrap_or(0));
    let sentinels = total_entries == 0xFFFF
        || cd_offset == 0xFFFF_FFFF
        || u32le(bytes, eocd + 12) == Some(0xFFFF_FFFF);
    if sentinels {
        // ZIP64 EOCD locator (0x07064b50) sits 20 bytes before EOCD;
        // it points at the ZIP64 EOCD record (0x06064b50).
        let locator = eocd.checked_sub(20).ok_or_else(|| {
            "ZIP64 locator missing before end-of-directory record".to_string()
        })?;
        if u32le(bytes, locator) != Some(0x0706_4b50) {
            return Err("ZIP64 end-of-directory locator not found; refusing archive".to_string());
        }
        let z64 = usize::try_from(u64le(bytes, locator + 8).unwrap_or(u64::MAX))
            .map_err(|_| "ZIP64 directory offset overflow".to_string())?;
        if u32le(bytes, z64) != Some(0x0606_4b50) {
            return Err("ZIP64 end-of-directory record not found; refusing archive".to_string());
        }
        total_entries = u64le(bytes, z64 + 32).unwrap_or(0);
        cd_offset = u64le(bytes, z64 + 48).unwrap_or(u64::MAX);
    }
    let mut pos = usize::try_from(cd_offset)
        .map_err(|_| "ZIP central directory offset overflow".to_string())?;
    let mut seen_raw: Vec<Vec<u8>> = Vec::new();
    let mut seen_effective: Vec<Vec<u8>> = Vec::new();
    let mut count: u64 = 0;
    while count < total_entries {
        if u32le(bytes, pos) != Some(0x0201_4b50) {
            return Err(format!(
                "malformed ZIP central directory at entry {count}; refusing archive"
            ));
        }
        let name_len = usize::from(u16le(bytes, pos + 28)
            .ok_or_else(|| "truncated ZIP central directory entry".to_string())?);
        let extra_len = usize::from(u16le(bytes, pos + 30).unwrap_or(0));
        let comment_len = usize::from(u16le(bytes, pos + 32).unwrap_or(0));
        let name_start = pos.checked_add(46).ok_or_else(|| {
            "ZIP central directory offset overflow".to_string()
        })?;
        let name_end = name_start.checked_add(name_len).ok_or_else(|| {
            "ZIP central directory entry overflow".to_string()
        })?;
        let extra_end = name_end.checked_add(extra_len).ok_or_else(|| {
            "ZIP central directory extra overflow".to_string()
        })?;
        let name = bytes.get(name_start..name_end).ok_or_else(|| {
            "truncated ZIP central directory entry name".to_string()
        })?;
        let extra = bytes.get(name_end..extra_end).ok_or_else(|| {
            "truncated ZIP central directory extra field".to_string()
        })?;
        let effective = effective_zip_entry_name(name, extra);
        if seen_raw.iter().any(|n| n == name) || seen_effective.iter().any(|n| n == effective) {
            return Err(format!(
                "duplicate ZIP entry '{}'",
                String::from_utf8_lossy(effective)
            ));
        }
        seen_raw.push(name.to_vec());
        seen_effective.push(effective.to_vec());
        pos = extra_end
            .checked_add(comment_len)
            .ok_or_else(|| "ZIP central directory entry overflow".to_string())?;
        count += 1;
    }
    Ok(total_entries)
}

/// Open and fully validate a `.zflat` archive from `bytes`.
/// Manifest-less archives fall back to entry auto-detection.
pub fn load_zflat_bytes(bytes: &[u8]) -> Result<LoadedZflat, String> {
    let cd_entry_count = reject_duplicate_zip_entries(bytes)?;
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| format!("not a readable ZIP/.zflat archive: {e}"))?;
    if archive.len() as u64 != cd_entry_count {
        return Err(format!(
            "duplicate ZIP entry detected: central directory has {cd_entry_count} entries, \
             but decoded archive collapsed to {}",
            archive.len()
        ));
    }

    // Validate every entry name up front and reject duplicates.
    let mut names: Vec<String> = Vec::new();
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("ZIP entry {i}: {e}"))?;
        let name = entry.name().to_string();
        validate_rel_path(&name).map_err(|e| format!("ZIP entry name: {e}"))?;
        if entry.enclosed_name().is_none() && !name.ends_with('/') {
            return Err(format!("ZIP entry '{name}' escapes the archive"));
        }
        if names.contains(&name) {
            return Err(format!("duplicate ZIP entry '{name}'"));
        }
        names.push(name);
    }

    let entry_index = |archive_names: &[String], want: &str| -> Option<usize> {
        archive_names.iter().position(|n| n == want)
    };
    let read_entry = |archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
                      idx: usize,
                      cap: u64,
                      what: &str|
     -> Result<Vec<u8>, String> {
        let mut entry = archive
            .by_index(idx)
            .map_err(|e| format!("ZIP entry for {what}: {e}"))?;
        read_capped(&mut entry, cap, what)
    };

    // Manifest (optional).
    let mut manifest: Option<ZflatManifest> = None;
    if let Some(idx) = entry_index(&names, "manifest.json") {
        let raw = read_entry(&mut archive, idx, MAX_MANIFEST_BYTES, "manifest.json")?;
        let m: ZflatManifest = serde_json::from_slice(&raw)
            .map_err(|e| format!("manifest.json parse: {e}"))?;
        m.validate()?;
        manifest = Some(m);
    }

    // Program entry: manifest first, else the single *.flat entry.
    let program_name: String = if let Some(m) = &manifest {
        if entry_index(&names, &m.program).is_none() {
            return Err(format!(
                "manifest program entry '{}' is missing from the archive",
                m.program
            ));
        }
        m.program.clone()
    } else {
        let flats: Vec<&String> = names
            .iter()
            .filter(|n| !n.ends_with('/') && n.to_ascii_lowercase().ends_with(".flat"))
            .collect();
        match flats.len() {
            1 => flats[0].clone(),
            0 => {
                return Err(
                    "no manifest.json and no '*.flat' program entry in archive".to_string()
                )
            }
            n => {
                return Err(format!(
                    "no manifest.json and {n} '*.flat' entries in archive (expected exactly one)"
                ))
            }
        }
    };
    let program_idx = entry_index(&names, &program_name).unwrap();
    let program_bytes = read_entry(
        &mut archive,
        program_idx,
        MAX_PROGRAM_BYTES,
        &format!("program entry '{program_name}'"),
    )?;

    // Asset entry: manifest first, else the single supported asset.
    let asset: Option<EmbeddedAsset> = if let Some(m) = &manifest {
        if let Some(asset_name) = &m.asset {
            let idx = entry_index(&names, asset_name).ok_or_else(|| {
                format!("manifest asset entry '{asset_name}' is missing from the archive")
            })?;
            let stored = read_entry(
                &mut archive,
                idx,
                MAX_ASSET_BYTES,
                &format!("asset entry '{asset_name}'"),
            )?;
            if let Some(expected) = m.sha256.as_ref().and_then(|s| s.asset.as_ref()) {
                verify_digest(expected, &stored, &format!("asset entry '{asset_name}'"))?;
            }
            Some(materialize_asset(asset_name, stored)?)
        } else {
            None
        }
    } else {
        let assets: Vec<&String> = names
            .iter()
            .filter(|n| !n.ends_with('/') && is_supported_asset_entry(n))
            .collect();
        match assets.len() {
            0 => None,
            1 => {
                let asset_name = assets[0].clone();
                let idx = entry_index(&names, &asset_name).unwrap();
                let stored = read_entry(
                    &mut archive,
                    idx,
                    MAX_ASSET_BYTES,
                    &format!("asset entry '{asset_name}'"),
                )?;
                Some(materialize_asset(&asset_name, stored)?)
            }
            n => {
                return Err(format!(
                    "{n} supported asset entries in manifest-less archive (expected at most one)"
                ))
            }
        }
    };

    if let Some(m) = &manifest {
        if let Some(expected) = m.sha256.as_ref().and_then(|s| s.program.as_ref()) {
            verify_digest(expected, &program_bytes, "program entry")?;
        }
    }

    Ok(LoadedZflat {
        manifest,
        program_name,
        program_bytes,
        asset,
    })
}

/// Verify-then-decompress an asset: digest checks happen against
/// the stored bytes in the caller; gzip payloads (`.gz` suffix or
/// magic) are transparently decompressed here.
fn materialize_asset(entry_name: &str, stored: Vec<u8>) -> Result<EmbeddedAsset, String> {
    let gzipped = entry_name.to_ascii_lowercase().ends_with(".gz") || has_gzip_magic(&stored);
    if gzipped {
        let raw = gunzip_capped(&stored, &format!("asset entry '{entry_name}'"))?;
        Ok(EmbeddedAsset {
            name: ungzipped_name(entry_name),
            bytes: raw,
        })
    } else {
        Ok(EmbeddedAsset {
            name: entry_name.to_string(),
            bytes: stored,
        })
    }
}

/// Open and validate a `.zflat` archive file.
pub fn load_zflat(path: &Path) -> Result<LoadedZflat, String> {
    let label = format!("zflat archive '{}'", path.display());
    let bytes = read_file_capped(path, MAX_ARCHIVE_BYTES as usize, &label)?;
    load_zflat_bytes(&bytes)
}

/// Options for [`pack_zflat`]. `None` fields take the heuristic
/// defaults documented in `ZFLAT_SPEC.md`.
#[derive(Debug, Clone)]
pub struct PackOptions {
    pub program: PathBuf,
    pub asset: Option<PathBuf>,
    pub output: PathBuf,
    pub title: Option<String>,
    pub abi: Option<String>,
    pub asset_addr: Option<usize>,
    pub mem_mib: Option<usize>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub clock_hz: Option<u32>,
    pub keymap: Option<String>,
}

/// Summary of a written `.zflat` archive.
#[derive(Debug, Clone)]
pub struct PackReport {
    pub output_path: PathBuf,
    pub manifest: ZflatManifest,
    pub program_size: usize,
    pub asset_size: Option<usize>,
    pub compressed_size: usize,
    pub program_sha256: String,
    pub asset_sha256: Option<String>,
}

fn title_from_stem(stem: &str) -> String {
    let words: Vec<String> = stem
        .split(|c: char| c == '_' || c == '-' || c == '.')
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

/// Heuristic `(abi, keymap, width, height, clock_hz)` for a
/// program file name and optional asset file name.
fn pack_heuristics(program: &Path, asset: Option<&Path>) -> (&'static str, &'static str, u32, u32, u32) {
    let prog = program
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let asset_name = asset
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let asset_stem = ungzipped_name(&asset_name);
    if prog.contains("doom") || asset_stem.ends_with(".wad") {
        ("doom_guest_v1", "doom", 320, 200, 35)
    } else if prog.contains("snes") || asset_stem.ends_with(".sfc") || asset_stem.ends_with(".smc") {
        ("snes_guest_v1", "snes", 256, 224, 60)
    } else if prog.contains("descent") || asset_stem.ends_with(".dhb1") {
        ("descent_guest_v1", "descent", 320, 200, 35)
    } else if prog.contains("ra_guest") || prog.contains("redalert") || prog.contains("red_alert") {
        ("ra_guest_v1", "redalert", 320, 200, 30)
    } else if prog.contains("clayfighter") || prog.contains("qagame") {
        ("state_snapshot_v1", "clayfighter", 320, 200, 30)
    } else {
        ("generic", "default", 320, 200, 35)
    }
}

/// Create a unique sibling temp file next to `output` with
/// `create_new` semantics, retrying on name collisions so a
/// pre-existing `<output>.tmp` (or another packer's temp file)
/// is never clobbered.
fn create_unique_temp_file(output: &Path) -> Result<(PathBuf, std::fs::File), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    for _ in 0..1024 {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = parent.join(format!(
            ".zflat-pack-{}-{n}-{nanos}.tmp",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed to create temp file '{}': {e}",
                    candidate.display()
                ))
            }
        }
    }
    Err(format!(
        "failed to create a unique temp file in '{}'",
        parent.display()
    ))
}

fn round_up_mem_mib(bytes_needed: usize) -> usize {
    let mib = 1024 * 1024;
    bytes_needed.div_ceil(mib).max(64)
}

/// Build a `.zflat` cartridge from a raw `.flat` program and an
/// optional asset. A gzipped input asset is decompressed first
/// and stored under its canonical raw name, so ZIP DEFLATE
/// compresses the raw asset exactly once. The archive is written
/// atomically via a sibling temporary file.
pub fn pack_zflat(opts: &PackOptions) -> Result<PackReport, String> {
    if let Some(abi) = &opts.abi {
        if !ABIS.contains(&abi.as_str()) {
            return Err(format!(
                "unsupported --abi '{abi}' (expected one of {})",
                ABIS.join(", ")
            ));
        }
    }
    if let Some(keymap) = &opts.keymap {
        if !KEYMAPS.contains(&keymap.as_str()) {
            return Err(format!(
                "unsupported --keymap '{keymap}' (expected one of {})",
                KEYMAPS.join(", ")
            ));
        }
    }

    let program_label = format!("program '{}'", opts.program.display());
    let program_bytes = read_file_capped(
        &opts.program,
        MAX_PROGRAM_BYTES as usize,
        &program_label,
    )?;
    let program_sha256 = sha256_hex(&program_bytes);

    // Canonical raw asset: decompress gzip inputs before packing.
    let mut asset_entry: Option<(String, Vec<u8>)> = None;
    let mut asset_sha256: Option<String> = None;
    if let Some(asset_path) = &opts.asset {
        let asset_label = format!("asset '{}'", asset_path.display());
        let raw = read_file_capped(asset_path, MAX_ASSET_BYTES as usize, &asset_label)?;
        let file_name = asset_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "asset".to_string());
        let gzipped =
            file_name.to_ascii_lowercase().ends_with(".gz") || has_gzip_magic(&raw);
        let (entry_name, bytes) = if gzipped {
            let what = format!("asset '{}'", asset_path.display());
            (
                ungzipped_name(&file_name),
                gunzip_capped(&raw, &what)?,
            )
        } else {
            (file_name, raw)
        };
        if bytes.len() as u64 > MAX_ASSET_BYTES {
            return Err("asset exceeds the 512 MiB limit".to_string());
        }
        asset_sha256 = Some(sha256_hex(&bytes));
        asset_entry = Some((format!("assets/{entry_name}"), bytes));
    }

    let (heur_abi, heur_keymap, heur_w, heur_h, heur_hz) =
        pack_heuristics(&opts.program, opts.asset.as_deref());
    let asset_addr = opts.asset_addr.unwrap_or(16 * 1024 * 1024);
    let asset_len = asset_entry.as_ref().map(|(_, b)| b.len()).unwrap_or(0);
    let mem_mib = match opts.mem_mib {
        Some(m) => m,
        None => {
            let needed = asset_addr
                .checked_add(asset_len)
                .and_then(|n| n.checked_add(16 * 1024 * 1024))
                .ok_or_else(|| {
                    "asset address plus asset length overflows guest memory size".to_string()
                })?;
            round_up_mem_mib(needed)
        }
    };
    crate::cartridge::checked_mem_bytes(Some(mem_mib), asset_addr, asset_len)?;
    let title = opts.title.clone().unwrap_or_else(|| {
        let stem = opts
            .program
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        title_from_stem(&stem)
    });

    let manifest = ZflatManifest {
        format: ZFLAT_FORMAT.to_string(),
        title: Some(title),
        abi: Some(opts.abi.clone().unwrap_or_else(|| heur_abi.to_string())),
        program: "program.flat".to_string(),
        asset: asset_entry.as_ref().map(|(name, _)| name.clone()),
        asset_addr: Some(asset_addr),
        mem_mib: Some(mem_mib),
        width: Some(opts.width.unwrap_or(heur_w)),
        height: Some(opts.height.unwrap_or(heur_h)),
        clock_hz: Some(opts.clock_hz.unwrap_or(heur_hz)),
        keymap: Some(
            opts.keymap
                .clone()
                .unwrap_or_else(|| heur_keymap.to_string()),
        ),
        sha256: Some(ZflatSha256 {
            program: Some(program_sha256.clone()),
            asset: asset_sha256.clone(),
        }),
    };
    manifest.validate()?;
    let manifest_json =
        serde_json::to_string_pretty(&manifest).map_err(|e| format!("manifest encode: {e}"))?;

    let (tmp_path, tmp_file) = create_unique_temp_file(&opts.output)?;
    let write_result = (|| -> Result<usize, String> {
        let mut zip = zip::ZipWriter::new(tmp_file);
        let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("manifest.json", options.clone())
            .map_err(|e| format!("zip manifest entry: {e}"))?;
        zip.write_all(manifest_json.as_bytes())
            .map_err(|e| format!("zip manifest write: {e}"))?;
        zip.start_file("program.flat", options.clone())
            .map_err(|e| format!("zip program entry: {e}"))?;
        zip.write_all(&program_bytes)
            .map_err(|e| format!("zip program write: {e}"))?;
        if let Some((name, bytes)) = &asset_entry {
            zip.start_file(name.as_str(), options)
                .map_err(|e| format!("zip asset entry: {e}"))?;
            zip.write_all(bytes)
                .map_err(|e| format!("zip asset write: {e}"))?;
        }
        let file = zip
            .finish()
            .map_err(|e| format!("zip finish: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("failed to sync '{}': {e}", tmp_path.display()))?;
        drop(file);
        std::fs::metadata(&tmp_path)
            .map(|m| m.len() as usize)
            .map_err(|e| format!("failed to stat '{}': {e}", tmp_path.display()))
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    std::fs::rename(&tmp_path, &opts.output).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        format!(
            "failed to move '{}' into place at '{}': {e}",
            tmp_path.display(),
            opts.output.display()
        )
    })?;

    Ok(PackReport {
        compressed_size: write_result.unwrap(),
        output_path: opts.output.clone(),
        asset_size: asset_entry.as_ref().map(|(_, b)| b.len()),
        program_size: program_bytes.len(),
        manifest,
        program_sha256,
        asset_sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rel_path_validation_rejects_traversal() {
        assert!(validate_rel_path("program.flat").is_ok());
        assert!(validate_rel_path("assets/freedoom1.wad").is_ok());
        assert!(validate_rel_path("/program.flat").is_err());
        assert!(validate_rel_path("../program.flat").is_err());
        assert!(validate_rel_path("assets/../../etc/passwd").is_err());
        assert!(validate_rel_path("assets\\evil.wad").is_err());
        assert!(validate_rel_path("C:/evil.flat").is_err());
        assert!(validate_rel_path("").is_err());
    }

    #[test]
    fn title_from_stem_title_cases() {
        assert_eq!(title_from_stem("doom_guest"), "Doom Guest");
        assert_eq!(title_from_stem("snes_guest_pure"), "Snes Guest Pure");
        assert_eq!(title_from_stem(""), "UPLC Cartridge");
    }

    #[test]
    fn read_file_capped_rejects_one_byte_over_cap() {
        let dir = std::env::temp_dir().join(format!(
            "uplcrane-zflat-test-{}-capped",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let at_cap = dir.join("at-cap.bin");
        let over_cap = dir.join("over-cap.bin");
        std::fs::write(&at_cap, b"1234").unwrap();
        std::fs::write(&over_cap, b"12345").unwrap();
        assert_eq!(read_file_capped(&at_cap, 4, "test file").unwrap(), b"1234");
        let err = read_file_capped(&over_cap, 4, "test file").unwrap_err();
        assert!(err.contains("exceeds"), "err: {err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pack_does_not_clobber_preexisting_tmp_file() {
        let dir = std::env::temp_dir().join(format!(
            "uplcrane-zflat-test-{}-packtmp",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("game.flat");
        std::fs::write(&program, b"dummy-program").unwrap();
        let output = dir.join("game.zflat");
        let sentinel_tmp = {
            let mut p = output.clone().into_os_string();
            p.push(".tmp");
            PathBuf::from(p)
        };
        std::fs::write(&sentinel_tmp, b"sentinel-do-not-clobber").unwrap();
        let report = pack_zflat(&PackOptions {
            program,
            asset: None,
            output: output.clone(),
            title: None,
            abi: None,
            asset_addr: None,
            mem_mib: None,
            width: None,
            height: None,
            clock_hz: None,
            keymap: None,
        })
        .unwrap();
        assert_eq!(report.program_size, b"dummy-program".len());
        assert!(output.is_file());
        assert_eq!(
            std::fs::read(&sentinel_tmp).unwrap(),
            b"sentinel-do-not-clobber"
        );
        let loaded = load_zflat(&output).unwrap();
        assert_eq!(loaded.program_bytes, b"dummy-program");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ungzipped_name_strips_gz_suffix() {
        assert_eq!(ungzipped_name("freedoom1.wad.gz"), "freedoom1.wad");
        assert_eq!(ungzipped_name("rom.SFC.GZ"), "rom.SFC");
        assert_eq!(ungzipped_name("rom.sfc"), "rom.sfc");
    }
}
