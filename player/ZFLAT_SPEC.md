# `.zflat` v1 cartridge specification

A `.zflat` cartridge is a standard ZIP archive (DEFLATE-compressed
entries) with the `.zflat` extension. It bundles one UPLC `.flat`
program and, optionally, one game asset pack, so a game runs from
a single file:

| Entry | Required | Contents |
| --- | --- | --- |
| `manifest.json` | No (see fallback rules) | Cartridge metadata, §2 |
| `program.flat` | Yes | The UPLC program, executed by uplcrane's Cranelift Lazy Tier-2 JIT |
| `assets/<name>` | No | Raw game asset (WAD, ROM, …), copied to guest linear memory at `asset_addr` before `init_fn` runs |

Entry names are case-sensitive ZIP paths. `uplcrane-player pack`
writes entries in the order `manifest.json`, `program.flat`,
`assets/<name>`.

## 1. Program entry protocol

`program.flat` is an ordinary uplcrane `.flat` file. Evaluated,
it must produce `Constr 0` with 3..=8 fields:

```text
[init_fn, tick_fn, fb_info_fn, key_down_fn?, key_up_fn?,
 sound_ptr_fn?, init_net_fn?, net_tick_fn?]
```

`0` in an optional slot means absent. The host copies the asset
(if any) to `asset_addr`, calls
`init_fn(Constr 0 [asset_addr, asset_len])`, then drives
`tick_fn(tic)` once per tic (first tic is 1) and reads
`fb_info_fn(unit) -> Constr 0 [fb_ptr, gametic]` each frame.
Keyboard guests receive `key_down_fn(key)` / `key_up_fn(key)`
events between tics. SNES lockstep guests may instead expose
`net_tick_fn(tic, p1_u16, p2_u16)`, called every tic with the
current 12-bit joypad masks (bit 0 B, 1 Y, 2 Select, 3 Start,
4 Up, 5 Down, 6 Left, 7 Right, 8 A, 9 X, 10 L, 11 R).

Pure-simulation guests (`state_snapshot_v1`) return a non-RGBA
state record from `fb_info_fn` instead of a framebuffer. Known
snapshot magics are Clay Fighter (`CFSN`, u32 LE `0x4346534E`,
1616-byte record) and Quake III qagame (`Q3GA`, u32 LE
`0x51434741`). The player detects these after init, ticks the
real JIT program, hashes the real state record with SHA-256,
and shows a telemetry view instead of drawing garbage memory
as pixels.

## 2. `manifest.json` schema

```json
{
  "format": "zflat/1",
  "title": "Freedoom Phase 1",
  "abi": "doom_guest_v1",
  "program": "program.flat",
  "asset": "assets/freedoom1.wad",
  "asset_addr": 16777216,
  "mem_mib": 64,
  "width": 320,
  "height": 200,
  "clock_hz": 35,
  "keymap": "doom",
  "sha256": {
    "program": "<64-hex>",
    "asset": "<64-hex>"
  }
}
```

Only `format` (must equal `"zflat/1"`) and `program` (entry
name of the `.flat`, usually `program.flat`) are required. All
other fields are optional:

| Field | Type | Default when omitted |
| --- | --- | --- |
| `title` | string | Program file stem, title-cased |
| `abi` | string | Heuristic from program/asset names (`generic` if unknown) |
| `asset` | string | Auto-detected single asset entry, or none |
| `asset_addr` | integer | 16777216 (16 MiB) |
| `mem_mib` | integer | 64, expanded in 16 MiB steps when `asset_addr + asset_len + 16 MiB` needs more |
| `width` / `height` | integer | From `abi` (320x200 pixel guests, 256x224 SNES) |
| `clock_hz` | integer | From `abi` (35 pixel guests, 60 SNES, 30 Red Alert) |
| `keymap` | string | From `abi` (`default` if unknown) |
| `sha256.program` | 64-char hex | Not verified when omitted |
| `sha256.asset` | 64-char hex | Not verified when omitted |

Supported `abi` hints: `doom_guest_v1`, `snes_guest_v1`,
`descent_guest_v1`, `ra_guest_v1`, `state_snapshot_v1`,
`generic`.

Supported `keymap` values: `doom`, `descent`, `snes`,
`redalert`, `clayfighter`, `default`.

Manifest hints are advisory first-pass detection. The player
refines the cartridge kind after guest init by probing the
framebuffer pointer (Red Alert `RAST` state blob at
`fb_ptr + 256000`, snapshot magics above), so a wrong or
missing hint cannot make it draw non-framebuffer memory as
pixels.

## 3. Manifest-less fallback

If `manifest.json` is omitted, the player auto-detects:

- the program: the single `*.flat` entry in the archive.
  Zero or more than one `.flat` entries is an error.
- the asset: the single entry whose name ends with `.wad`,
  `.dhb1`, `.sfc`, `.smc`, `.pak`, `.pk3`, `.mix`, or `.grf`
  (each optionally followed by `.gz`). More than one such
  entry is an ambiguity error.

When a manifest is present, `program` (and `asset`, when
present) name the entries directly and fallback detection is
not used.

## 4. Security and validation rules

Loading fails closed on any of:

- an entry name or manifest path (`program`, `asset`) that is
  empty, absolute, starts with `/`, carries a drive prefix
  (`C:`), contains a `..` path component, a backslash `\`, or
  control characters;
- duplicate entry names, or an entry whose resolved path
  escapes the archive;
- `format` other than `"zflat/1"`, or an unsupported `abi` /
  `keymap` value, or out-of-range `width` / `height` /
  `clock_hz` / `mem_mib`;
- decompressed entry sizes above the caps, enforced with
  `Read::take` while reading: `manifest.json` 1 MiB,
  program 256 MiB, asset 512 MiB;
- a `sha256` digest that is not 64 hex characters, or that
  does not match (case-insensitive) the SHA-256 of the stored
  entry bytes. Asset digests are always checked against the
  stored ZIP entry bytes, before any gzip decompression.

A stored asset whose entry name ends with `.gz` or whose
bytes start with the gzip magic `0x1f 0x8b` is transparently
gunzipped (512 MiB cap) before being copied into guest memory.

## 5. Packing with `uplcrane-player pack`

```sh
uplcrane-player pack --program doom_guest.flat \
  --asset freedoom1.wad.gz \
  --title "Freedoom Phase 1" \
  -o freedoom.zflat

uplcrane-player pack --program snes_guest_pure.flat \
  --asset flappy_cooper.sfc \
  --width 256 --height 224 --clock-hz 60 --keymap snes \
  -o flappy.zflat
```

`pack` reads `--program <FILE.flat>` (required) and an
optional `--asset <FILE>`. A gzipped asset input (`.gz`
suffix or gzip magic) is decompressed first and stored under
its canonical raw name (`assets/freedoom1.wad`), so ZIP
DEFLATE compresses the raw asset exactly once with no double
compression; `manifest.json` records the canonical asset's
SHA-256. `title`, `abi`, `keymap`, `width`, `height`,
`clock_hz`, `mem_mib`, and `asset_addr` default from
program/asset filename heuristics (DOOM `.wad` 320x200@35,
SNES `.sfc`/`.smc` 256x224@60, Descent `.dhb1` 320x200@35,
Red Alert 320x200@30, snapshot guests 320x200@30, otherwise
generic 320x200@35; `mem_mib` is 64 unless the asset needs
more room) and can each be overridden (`--title`, `--abi`,
`--asset-addr`, `--mem-mib`, `--width`, `--height`,
`--clock-hz`, `--keymap`). The archive is written atomically
(temp file + rename) and `pack` prints the output path, entry
sizes, compressed size, and SHA-256 digests.

## 6. Playing and headless verification

```sh
uplcrane-player freedoom.zflat                 # GUI
uplcrane-player doom_guest.flat --asset freedoom1.wad

uplcrane-player freedoom.zflat \
  --headless-shot shot.png --tics 120 --verify-replay
```

`--headless-shot` runs the real JIT program headlessly,
writes the guest framebuffer (or a diagnostic PNG rendered
from the snapshot record bytes for state-snapshot guests),
and prints the frame SHA-256. `--verify-replay` reboots a
fresh `LazyCompiledProgram` from tic 0, replays the same tic
count with no input changes, and asserts bit-exact SHA-256
parity between the two runs.
