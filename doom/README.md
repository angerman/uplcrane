# doom — v0.9.0 M1A Wave 1: `pure-doom` guest + native reference

Deterministic C guest (`c/doom_guest.c`, one TU built both native and
wasm32) wrapping vendored [PureDOOM](https://github.com/Daivuk/PureDOOM)
(`third_party/PureDOOM.h`, MIT — license/id header intact), plus the native
`doom_ref` oracle Wave 2 (`wasm2uplc` + `doom-host`) must match bit-exactly.

## Assets (never committed)

`scripts/fetch_assets.sh` (idempotent; `FORCE=1` refetches) downloads:

- `third_party/PureDOOM.h` — Daivuk/PureDOOM `master`, MIT.
- `assets/freedoom1.wad` — Freedoom 0.13.0 (BSD-3-Clause), gitignored,
  28,795,076 bytes, SHA-256
  `7323bcc168c5a45ff10749b339960e98314740a734c30d4b9f3337001f9e703d`.

`doom/.gitignore` covers `assets/*.wad`, `build/`, `*.wasm`, `*.flat`,
`doom_ref`, `*.ppm`.

## Build

```bash
doom/scripts/fetch_assets.sh
doom/scripts/build_guest.sh   # doom/build/doom_guest.wasm + doom/build/doom_ref + stats
doom/build/doom_ref           # native oracle (options: --tics=N --ppm=PATH)
```

`build_guest.sh` finds a wasm32 clang + `wasm-ld` on PATH, else the
nix-store emscripten LLVM, else `nix-shell -p llvmPackages...`.
The wasm build is
`clang --target=wasm32 -O2 -nostdlib -fno-builtin -Wl,--no-entry
-Wl,--export-memory --export=doom_guest_{init,tick,fb_ptr,gametic}
--initial-memory=33554432 --max-memory=33554432 -z stack-size=65536
--stack-first`. `MEM_BYTES=67108864 doom/scripts/build_guest.sh` builds a
64 MiB variant (used only to cross-check the full WAD in Node, below).

## Guest contract (`c/doom_guest.c`)

Zero libc/POSIX I/O in the wasm build (own `memcpy/memset/memmove/memcmp`
under `-fno-builtin`; no-op `doom_print`/`doom_exit`):

- `doom_guest_init(wad_ptr, wad_len)` — installs callbacks, then
  `doom_init(1, ["doom"], 0)`. File I/O serves any path ending in
  `doom1.wad` from the host-supplied in-memory WAD (all other
  `IdentifyVersion` probes fail → shareware mode loads this IWAD;
  `DOOMWADDIR`/`HOME` getenv → `"."`). `doom_gettime` returns
  `ms = tic*1000/35` split into sec/usec. `mb_used` is pinned to 6 so
  the 6 MiB zone is identical on 64-bit native and wasm32 hosts.
- `doom_guest_tick(tic_num)` — sets the deterministic clock and calls
  `doom_force_update()` (exactly one singletics tic). `doom_update()`
  is deliberately not used: its `I_GetTime()` delta loops over the
  quantised `usec*35/1e6` clock and would drop/duplicate tics.
- `doom_guest_fb_ptr()` — guest address of the 320×200 RGBA framebuffer
  (256,000 bytes, alpha=255), via `doom_get_framebuffer(4)`.
- `doom_guest_gametic()` — engine `gametic`.

Allocator: deterministic bump + first-fit free-list (`doom_malloc` /
`doom_free`). wasm32 heap is the fixed guest range
`[0x100000, 0xF00000)` — above wasm-ld stack/data (static end 204,592,
see stats) and below the 16 MiB WAD slot. Native uses an identical
14 MiB static array, so block layout matches.

## Native reference (`doom_ref`, clang -O2, 2,000 tics)

Attract sequence (`DEMO1`): host calls `doom_guest_tick(1..=2000)`.

| quantity | value |
|---|---|
| final `gametic` | **1958** (42 of 2000 calls are screen-wipe tics) |
| framebuffer size | 256,000 bytes (320×200×4 RGBA) |
| framebuffer SHA-256 | `e1763d711afedc0d47f327a7dd7094eaf210f64d2355d4add5d688477004d82e` |
| framebuffer BLAKE2b-256 | `8770d0ca863ad59b957211786fa6a3ac1f39f34dd641c6374d7d04d06d69184a` |

Intermediate checkpoints: 100 tics → gametic 100,
SHA-256 `6e2a4ac4c5bdabb8ed0b2ab7242ae13427089d7c6adc2fe8d6f130535f70909b`;
500 tics → gametic 458,
SHA-256 `c5cef2ca5eec3c6daf838ddd9d07bfb6e25d0c36d101f058e44919dfa0433ff3`.
Repeated runs are bit-identical, and the C SHA-256 was cross-checked
against Python `hashlib` over the `--ppm` dump (RGBA re-expanded).

The same guest compiled to wasm32 (64 MiB-memory variant, WAD at
16 MiB) and run under Node reproduces gametic 1958 and the identical
framebuffer SHA-256 above — native/wasm parity at the C level.

## `doom_guest.wasm` stats (32 MiB build; `scripts/wasm_stats.py`)

| quantity | value |
|---|---|
| file size | 490,179 bytes |
| functions | 445 declared, 0 imported |
| memory | 512 pages min = max (32 MiB), exported as `memory` |
| data segments | 2 (139,044 bytes; static end 204,592 = 0x31f30) |
| exports | `memory`, `doom_guest_init`, `doom_guest_tick`, `doom_guest_fb_ptr`, `doom_guest_gametic` |
| unique opcodes | 75 (see below) |

Unique opcodes (hex):
`02 03 0b 0c 0d 0e 0f 10 11 1a 1b 20 21 22 23 24 28 29 2c 2d 2e 2f 34 36 37 3a 3b 3e 41 42 44 45 46 47 48 49 4a 4b 4c 4d 4e 4f 63 66 6a 6b 6c 6d 6e 6f 70 71 72 73 74 75 76 7e 7f 83 86 87 88 a2 a3 a7 ac ad b7 b8 c0 c1 c4 fc02 fc0a`

As mnemonics: `block br br_if br_table call call_indirect drop end
f32.select f64.const f64.convert_i32_s f64.convert_i32_u f64.div f64.ge
f64.lt f64.mul global.get global.set i32.add i32.and i32.const
i32.div_s i32.div_u i32.eq i32.eqz i32.extend16_s i32.extend8_s
i32.ge_s i32.ge_u i32.gt_s i32.gt_u i32.le_s i32.le_u i32.load
i32.load16_s i32.load16_u i32.load8_s i32.load8_u i32.lt_s i32.lt_u
i32.mul i32.ne i32.or i32.rem_s i32.rem_u i32.shl i32.shr_s i32.shr_u
i32.store i32.store16 i32.store8 i32.sub i32.trunc_sat_f64_s
i32.wrap_i64 i32.xor i64.and i64.const i64.div_s i64.extend32_s
i64.extend_i32_s i64.extend_i32_u i64.load i64.load32_s i64.mul
i64.shl i64.shr_s i64.shr_u i64.store i64.store32 local.get local.set
local.tee loop memory.copy return`
(`fc 02` = `i32.trunc_sat_f64_s`, `fc 0a` = `memory.copy`; no `if`/`else`.)

Wave 2 (`wasm2uplc`) therefore needs: structured `block/loop/br/br_if/
br_table`, `call` + `call_indirect` (table dispatch), globals,
`memory.copy`, the loads/stores listed, i32 arithmetic/comparison,
a small i64 subset, and minimal f64 (`const/convert/div/ge/lt/mul` +
saturating trunc to i32, and `f32.select`).

## Wave 2 constraint found here (32 MiB vs full freedoom1.wad)

`freedoom1.wad` is 28,795,076 bytes (27.5 MiB). At the nominal 16 MiB
WAD slot it would end at ~43.5 MiB — beyond both the 32 MiB wasm
memory above and uplcrane-v2's 32 MiB linear memory, alongside the
guest heap `[1 MiB, 15 MiB)`. The full WAD therefore cannot be resident
verbatim in Wave 2's runner: it needs a trimmed IWAD containing only
the lumps the 2,000-tic attract/`DEMO1` path touches (or host-served
lumps). The guest API is placement-agnostic (`wad_ptr` is a host
argument), so this does not change the guest contract.

## Flat tag-127 symmetry (CABOL M0B)

`tests/m0_uplcrane_v2.rs::cabol_m0b_flat_tag127_exact_bytes_symmetry`
asserts CABOL's exact bytes decode and re-encode bit-identically here:

- `01 00 00 7f e0 01` → `Program 1.0.0 (Builtin MemLoadI8)` (ext_id 0)
- `01 00 00 7f e3 c1` → `Program 1.0.0 (Builtin FixedDiv16)` (ext_id 30)

Both already matched `flat.rs`/`flat_ast.rs` (bitstream LEB128 varuint,
no byte alignment before ext_id) — no framing fix was needed.


## M1A Hard Pivot Gate Results (`doom-host` on `uplcrane-v2` Lazy Tier-2)

Measured on macOS arm64 against unmodified `freedoom1.wad` (placed at `16 MiB` inside 64 MiB `RuntimeCtx` linear memory) and `doom/build/doom_guest.flat` (4,520,982 bytes):

```bash
cargo run --release --bin wasm2uplc -- doom/build/doom_guest.wasm -o doom/build/doom_guest.flat
./target/release/doom-host --tics 2000 --verify-ref
./target/release/doom-host --soak 10000
```

| M1A Hard Pivot Gate | Requirement | Measured | Status |
|---|---|---|---|
| 1. `DEMO1` 2,000-tic sustained FPS | `≥ 35 FPS` | **36.01 FPS** (2,000 tics in 55.55 s; **53.10 FPS** over 10,000 tics in 188.33 s) | **PASS** |
| 2. Bit-identical parity vs `doom_ref` (`clang -O2`) | `gametic == 1958`, identical SHA-256 & BLAKE2b-256 | `gametic = 1958`, SHA-256 `e1763d711afedc0d47f327a7dd7094eaf210f64d2355d4add5d688477004d82e`, BLAKE2b-256 `8770d0ca863ad59b957211786fa6a3ac1f39f34dd641c6374d7d04d06d69184a` | **PASS** |
| 3. 10,000-tic RSS delta (tic 500 → tic 10,000) | `< 1 MiB` | `2,650,718,208 B → 1,259,225,088 B` (delta **−1,391,493,120 B**) | **PASS** |
| 4. Lazy Tier-2 startup time | `< 2 s` | **529.8–740.1 ms** (343.5 ms in `lowering.rs`) | **PASS** |
