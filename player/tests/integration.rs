//! Integration tests for `.zflat` packing, loading,
//! manifest-less fallback, and fail-closed validation. These
//! never execute a guest program; execution is covered by the
//! headless binary verification against real `.flat` games.

use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use uplcrane_player::cartridge::{CartridgeKind, load_cartridge};
use uplcrane_player::zflat::{PackOptions, load_zflat, pack_zflat, sha256_hex};

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "uplcrane-player-test-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn pack_opts(program: &Path, asset: Option<&Path>, output: &Path) -> PackOptions {
    PackOptions {
        program: program.to_path_buf(),
        asset: asset.map(Path::to_path_buf),
        output: output.to_path_buf(),
        title: None,
        abi: None,
        asset_addr: None,
        mem_mib: None,
        width: None,
        height: None,
        clock_hz: None,
        keymap: None,
    }
}

fn write_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let options: zip::write::SimpleFileOptions =
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in entries {
            zip.start_file(*name, options.clone()).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }
    buf.into_inner()
}

/// Hand-roll a raw ZIP (stored entries) so duplicate entry
/// names can be crafted — `zip::ZipWriter` itself refuses to
/// write a second entry with the same name. CRCs are computed
/// properly even though the duplicate check fires first.
fn write_raw_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    let mut out: Vec<u8> = Vec::new();
    let mut centrals: Vec<(Vec<u8>, u32, u32, u32)> = Vec::new();
    for (name, data) in entries {
        let crc = crc32(data);
        let local_offset = out.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        centrals.push((name.as_bytes().to_vec(), crc, data.len() as u32, local_offset));
    }
    let cd_offset = out.len() as u32;
    for (name, crc, size, local_offset) in &centrals {
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version made by
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk start
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        out.extend_from_slice(&local_offset.to_le_bytes());
        out.extend_from_slice(name);
    }
    let cd_size = out.len() as u32 - cd_offset;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(raw).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn pack_roundtrip_loads_with_manifest_and_digests() {
    let dir = tmpdir("roundtrip");
    let program = dir.join("game.flat");
    let asset = dir.join("freedoom1.wad");
    std::fs::write(&program, b"dummy-flat-program").unwrap();
    std::fs::write(&asset, b"dummy-wad-bytes").unwrap();
    let out = dir.join("game.zflat");

    let report = pack_zflat(&pack_opts(&program, Some(&asset), &out)).unwrap();
    assert_eq!(report.program_size, b"dummy-flat-program".len());
    assert_eq!(report.asset_size, Some(b"dummy-wad-bytes".len()));
    assert_eq!(report.program_sha256, sha256_hex(b"dummy-flat-program"));
    assert_eq!(report.asset_sha256.as_deref(), Some(sha256_hex(b"dummy-wad-bytes").as_str()));
    assert!(report.compressed_size > 0);
    let manifest = report.manifest.clone();
    assert_eq!(manifest.format, "zflat/1");
    assert_eq!(manifest.program, "program.flat");
    assert_eq!(manifest.asset.as_deref(), Some("assets/freedoom1.wad"));
    assert_eq!(manifest.abi.as_deref(), Some("doom_guest_v1"));
    assert_eq!(manifest.keymap.as_deref(), Some("doom"));
    assert_eq!(manifest.width, Some(320));
    assert_eq!(manifest.height, Some(200));
    assert_eq!(manifest.clock_hz, Some(35));
    assert_eq!(manifest.mem_mib, Some(64));
    assert_eq!(manifest.asset_addr, Some(16 * 1024 * 1024));

    let loaded = load_zflat(&out).unwrap();
    assert_eq!(loaded.program_bytes, b"dummy-flat-program");
    let embedded = loaded.asset.expect("embedded asset");
    assert_eq!(embedded.name, "assets/freedoom1.wad");
    assert_eq!(embedded.bytes, b"dummy-wad-bytes");

    let resolved = load_cartridge(&out, None).unwrap();
    assert_eq!(resolved.source_format, ".zflat");
    assert_eq!(resolved.kind, CartridgeKind::Doom);
    assert_eq!(resolved.asset_bytes, b"dummy-wad-bytes");
    assert_eq!(resolved.flat_sha256, sha256_hex(b"dummy-flat-program"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn pack_gzipped_asset_is_canonicalized_uncompressed() {
    let dir = tmpdir("gzasset");
    let program = dir.join("doom_guest.flat");
    std::fs::write(&program, b"prog").unwrap();
    let raw_wad = vec![0xAAu8; 4096];
    let asset_gz = dir.join("freedoom1.wad.gz");
    std::fs::write(&asset_gz, gzip_bytes(&raw_wad)).unwrap();
    let out = dir.join("game.zflat");

    let report = pack_zflat(&pack_opts(&program, Some(&asset_gz), &out)).unwrap();
    // Stored raw once under its canonical name; digest is raw.
    assert_eq!(report.manifest.asset.as_deref(), Some("assets/freedoom1.wad"));
    assert_eq!(report.asset_sha256.as_deref(), Some(sha256_hex(&raw_wad).as_str()));
    assert_eq!(report.asset_size, Some(raw_wad.len()));

    let archive = std::fs::read(&out).unwrap();
    let mut zip = zip::ZipArchive::new(Cursor::new(archive)).unwrap();
    let names: Vec<String> = (0..zip.len())
        .map(|i| zip.by_index(i).unwrap().name().to_string())
        .collect();
    assert_eq!(
        names,
        vec![
            "manifest.json".to_string(),
            "program.flat".to_string(),
            "assets/freedoom1.wad".to_string()
        ]
    );

    let resolved = load_cartridge(&out, None).unwrap();
    assert_eq!(resolved.asset_bytes, raw_wad);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn manifest_less_archive_autodetects_program_and_asset() {
    let dir = tmpdir("manifestless");
    let bytes = write_zip(&[
        ("game.flat", b"prog-bytes"),
        ("assets/flappy.sfc", b"rom-bytes"),
    ]);
    let path = dir.join("bare.zflat");
    std::fs::write(&path, &bytes).unwrap();

    let loaded = load_zflat(&path).unwrap();
    assert!(loaded.manifest.is_none());
    assert_eq!(loaded.program_name, "game.flat");
    assert_eq!(loaded.asset.unwrap().bytes, b"rom-bytes".to_vec());

    let resolved = load_cartridge(&path, None).unwrap();
    assert_eq!(resolved.kind, CartridgeKind::Snes);
    assert_eq!((resolved.width, resolved.height, resolved.clock_hz), (256, 224, 60));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn duplicate_zip_entries_are_rejected_before_dedup() {
    // Real raw ZIP with TWO entries named "program.flat":
    // `ZipArchive` alone would silently deduplicate these.
    let bytes = write_raw_zip(&[("program.flat", b"one"), ("program.flat", b"two")]);
    let err = uplcrane_player::zflat::load_zflat_bytes(&bytes).unwrap_err();
    assert!(err.contains("duplicate"), "err: {err}");
    assert!(err.contains("program.flat"), "err: {err}");

    // Same fail-closed behavior for a duplicated manifest.
    let manifest = br#"{"format":"zflat/1","program":"program.flat"}"#;
    let bytes = write_raw_zip(&[
        ("manifest.json", &manifest[..]),
        ("manifest.json", &manifest[..]),
        ("program.flat", b"p"),
    ]);
    let err = uplcrane_player::zflat::load_zflat_bytes(&bytes).unwrap_err();
    assert!(err.contains("duplicate"), "err: {err}");
    assert!(err.contains("manifest.json"), "err: {err}");
}

#[test]
fn manifest_less_multiple_flat_entries_is_an_error() {
    let bytes = write_zip(&[("a.flat", b"a"), ("b.flat", b"b")]);
    let err = uplcrane_player::zflat::load_zflat_bytes(&bytes).unwrap_err();
    assert!(err.contains("exactly one"), "err: {err}");
}

#[test]
fn manifest_less_ambiguous_assets_is_an_error() {
    let bytes = write_zip(&[
        ("game.flat", b"p"),
        ("a.wad", b"a"),
        ("b.wad", b"b"),
    ]);
    let err = uplcrane_player::zflat::load_zflat_bytes(&bytes).unwrap_err();
    assert!(err.contains("asset entries"), "err: {err}");
}

#[test]
fn corrupted_manifest_sha256_fails_closed() {
    let manifest = format!(
        r#"{{"format":"zflat/1","program":"program.flat","sha256":{{"program":"{}"}}}}"#,
        "0".repeat(64)
    );
    let bytes = write_zip(&[
        ("manifest.json", manifest.as_bytes()),
        ("program.flat", b"real-program"),
    ]);
    let err = uplcrane_player::zflat::load_zflat_bytes(&bytes).unwrap_err();
    assert!(err.contains("SHA-256 mismatch"), "err: {err}");
}

#[test]
fn manifest_path_traversal_is_rejected() {
    for evil in ["../evil.flat", "/abs/evil.flat", "assets\\evil.flat"] {
        let manifest = serde_json::json!({
            "format": "zflat/1",
            "program": evil,
        })
        .to_string();
        let bytes = write_zip(&[
            ("manifest.json", manifest.as_bytes()),
            ("program.flat", b"p"),
        ]);
        let err = uplcrane_player::zflat::load_zflat_bytes(&bytes).unwrap_err();
        assert!(
            err.contains("program path") || err.contains("not allowed"),
            "evil={evil} err: {err}"
        );
    }
}

#[test]
fn unsupported_format_and_abi_are_rejected() {
    let bad_format = br#"{"format":"zflat/99","program":"program.flat"}"#;
    let bytes = write_zip(&[
        ("manifest.json", &bad_format[..]),
        ("program.flat", b"p"),
    ]);
    let err = uplcrane_player::zflat::load_zflat_bytes(&bytes).unwrap_err();
    assert!(err.contains("zflat/99"), "err: {err}");

    let bad_abi = br#"{"format":"zflat/1","program":"program.flat","abi":"nope_v9"}"#;
    let bytes = write_zip(&[
        ("manifest.json", &bad_abi[..]),
        ("program.flat", b"p"),
    ]);
    let err = uplcrane_player::zflat::load_zflat_bytes(&bytes).unwrap_err();
    assert!(err.contains("abi"), "err: {err}");
}

#[test]
fn stored_gzipped_asset_is_verified_then_decompressed() {
    let raw = b"raw-wad-content".to_vec();
    let stored = gzip_bytes(&raw);
    let manifest = format!(
        r#"{{"format":"zflat/1","program":"program.flat","asset":"assets/game.wad.gz","sha256":{{"asset":"{}"}}}}"#,
        sha256_hex(&stored)
    );
    let bytes = write_zip(&[
        ("manifest.json", manifest.as_bytes()),
        ("program.flat", b"p"),
        ("assets/game.wad.gz", &stored),
    ]);
    let loaded = uplcrane_player::zflat::load_zflat_bytes(&bytes).unwrap();
    let asset = loaded.asset.unwrap();
    assert_eq!(asset.name, "assets/game.wad");
    assert_eq!(asset.bytes, raw);
}

#[test]
fn doom_flat_without_asset_reports_asset_required() {
    let dir = tmpdir("assetrequired");
    let program = dir.join("doom_guest.flat");
    std::fs::write(&program, b"prog").unwrap();
    match load_cartridge(&program, None) {
        Err(uplcrane_player::cartridge::LoadError::AssetRequired {
            kind,
            expected_extensions,
        }) => {
            assert_eq!(kind, CartridgeKind::Doom);
            assert!(expected_extensions.iter().any(|e| e == ".wad"));
        }
        other => panic!("expected AssetRequired, got {other:?}"),
    }
    // With an explicit asset override it resolves.
    let wad = dir.join("x.wad");
    std::fs::write(&wad, b"wad").unwrap();
    let resolved = load_cartridge(&program, Some(&wad)).unwrap();
    assert_eq!(resolved.asset_bytes, b"wad".to_vec());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn unicode_path_duplicate_zip_entries_are_rejected() {
    // Craft a raw stored ZIP with two entries whose raw names differ
    // ("program.flat" vs "alias.flat"), but whose second entry carries
    // an Info-ZIP Unicode Path extra field (0x7075) resolving to
    // "program.flat". Both our CD scan and ZipArchive count check must
    // reject the effective-name collision fail-closed.
    fn crc32_of(data: &[u8]) -> u32 {
        let mut c = flate2::Crc::new();
        c.update(data);
        c.sum()
    }
    let mut extra = Vec::new();
    let target = b"program.flat";
    let raw2 = b"alias.flat";
    let payload_len = (1 + 4 + target.len()) as u16;
    extra.extend_from_slice(&0x7075u16.to_le_bytes());
    extra.extend_from_slice(&payload_len.to_le_bytes());
    extra.push(1u8); // Info-ZIP Unicode Path version 1
    extra.extend_from_slice(&crc32_of(raw2).to_le_bytes());
    extra.extend_from_slice(target);

    let entries: &[(&[u8], &[u8], &[u8])] = &[
        (b"program.flat", b"first", &[]),
        (raw2, b"second", &extra),
    ];
    let mut out = Vec::new();
    let mut offsets = Vec::new();
    for (name, data, ex) in entries {
        offsets.push(out.len() as u32);
        let crc = crc32_of(data);
        let len = data.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(ex.len() as u16).to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(ex);
        out.extend_from_slice(data);
    }
    let cd_start = out.len() as u32;
    for ((name, data, ex), off) in entries.iter().zip(offsets.iter()) {
        let crc = crc32_of(data);
        let len = data.len() as u32;
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(ex.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(ex);
    }
    let cd_size = out.len() as u32 - cd_start;
    let count = entries.len() as u16;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());

    let err = uplcrane_player::zflat::load_zflat_bytes(&out).unwrap_err();
    assert!(err.contains("duplicate"), "expected duplicate error, got: {err}");
}
