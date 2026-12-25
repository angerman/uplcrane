# uplcxx — freestanding C/C++ → wasm32 → `.flat` for UPLCrane

`uplccxx` compiles freestanding C99/C11 and C++11–C++20 guests to a
UPLC `.flat` program (via `wasm2uplc`) that runs on UPLCrane Tier-2
bit-identically to a native build. There is no libc/libstdc++
dependency: guests link the small deterministic runtime in
`src/uplcxx_rt.cpp` (or bring their own with `--no-rt`) and the
standard-name freestanding headers in `include/`.

```sh
uplcxx/uplccxx guest.cpp -o guest.flat
uplcxx/uplccxx src/*.c src/*.cpp -o guest.flat -I include -O2
```

## Guest ABI

wasm2uplc lowers a guest exporting the host protocol (see
`doom/README.md` for the full contract):

| export | signature | meaning |
| --- | --- | --- |
| `doom_guest_init` | `(wad_ptr, wad_len)` | one-time init; call `uplcxx::run_constructors()` + `uplcxx::heap_reset()` first |
| `doom_guest_tick` | `(tic_num) -> i32` | advance one deterministic tic, return checksum/result |
| `doom_guest_fb_ptr` | `() -> ptr` | guest-linear-memory address of the framebuffer |
| `doom_guest_gametic` | `() -> i32` | current tic count |

Mark the definitions with `UPLCXX_GUEST_ABI` (from
`uplcxx_fb.hpp`) for C linkage:

```cpp
#include "uplcxx_fb.hpp"

UPLCXX_GUEST_ABI void doom_guest_init(const void *wad, int wad_len) { /* ... */ }
UPLCXX_GUEST_ABI int doom_guest_tick(int tic) { /* ... */ }
UPLCXX_GUEST_ABI void *doom_guest_fb_ptr() { /* ... */ }
UPLCXX_GUEST_ABI int doom_guest_gametic() { /* ... */ }
```

Additional `--export` symbols are emitted in the wasm (and kept by
`--gc-sections`) but ignored by the current wasm2uplc host protocol.

## CLI

```
uplccxx <input.c|input.cpp...> -o <out.flat|out.wasm> [options]

  -I<dir> | -I <dir>              include path (repeatable)
  -D<name>[=value] | -D <...>    preprocessor define (repeatable)
  -O0|-O1|-O2|-O3|-Os|-Oz         optimization level (default -O2)
  --std <std>                     c99|gnu99|c11|gnu11|c++11|c++14|c++17|c++20
                                  (default c++17; .c files always use a
                                  C dialect, .cpp files a C++ dialect)
  --export <sym>                  wasm export (repeatable; none given =
                                  the four doom_guest_* defaults above)
  --gc-sections | --no-gc-sections
                                  dead-strip unreferenced sections
                                  (default on; -ffunction-sections
                                  -fdata-sections at compile time)
  --stack-size <bytes>            wasm stack (default 65536)
  --mem-size <bytes>              linear memory (default 33554432;
                                  K/M/G suffixes allowed, e.g. 32M).
                                  Must match the host RuntimeCtx size.
  --no-rt                         do not link uplcxx_rt.cpp (pure-C
                                  guests with their own runtime)
  --keep-wasm                     also keep the intermediate .wasm
  --wasm-only                     emit .wasm, skip .flat lowering
  --emit-stats                    print "uplccxx-stats: functions=N
                                  wasm_bytes=N flat_bytes=N
                                  compile_time_s=N" to stdout
  --cflag <arg> / --ldflag <arg>  escape hatches (repeatable)
  -o <file> | --output <file>     output path
```

Backwards compatible with the original form
`uplccxx <input.cpp...> -o <out.flat> [--mem-size BYTES] [--std c++17|c++20] [--keep-wasm]`.
Toolchain discovery: `$WASM_LD`/`$CLANGXX`/`$CLANG`, else
clang++/wasm-ld on PATH, else the nix-store emscripten LLVM, else
`nix-shell`; `wasm2uplc` via `$WASM2UPLC`, `<repo>/target/{release,debug}/`,
else `cargo build -p wasm2uplc`.

## Headers (`-I uplcxx/include`)

| header | contents |
| --- | --- |
| `<new>` | placement new, `std::nothrow_t`/`std::nothrow`, `std::align_val_t`, global `operator new`/`delete` declarations (incl. sized delete) |
| `<stdint.h>`, `<cstdint>` | `int8_t`…`uint64_t`, `intptr_t`, `uintptr_t`, `INT*_MIN/MAX`, `UINT*_MAX` |
| `<stddef.h>`, `<cstddef>` | `size_t`, `ptrdiff_t`, `nullptr_t`, `NULL`, `offsetof` |
| `<limits.h>`, `<climits>` | `CHAR_BIT`, `INT_MIN/MAX`, `LONG_*`, `LLONG_*`, … (long follows `__LONG_WIDTH__`) |
| `<string.h>`, `<cstring>` | `memcpy`, `memset`, `memmove`, `memcmp`, `strlen`, `strcmp`, `strncmp`, `strcpy`, `strncpy`, `strchr` (implemented in `uplcxx_rt.cpp`) |
| `<algorithm>` | `std::min`, `std::max`, `std::clamp`, `std::swap` |
| `uplcxx_fixed.hpp` | `uplcxx::Fixed16` — signed 16.16 fixed point (`from_int`/`to_int`/`add`/`sub`/`mul`/`div`/`abs`/`min`/`max`/`lerp` + operators). `mul`/`div` reproduce UPLCrane `FixedMul16`/`FixedDiv16` bit-for-bit, including saturating division (no trap, even on zero divisors) |
| `uplcxx_fb.hpp` | `Fb8` (8-bit palette, default 320×200) and `FbRgba` (RGBA8888) surfaces with clipped `fill_rect`/`put`/`clear`, `blit_pal8_to_rgba`, FNV-1a 32 and SHA-256 helpers, `UPLCXX_GUEST_ABI` |
| `uplcxx_rt.hpp` | deterministic allocator (`uplcxx::malloc/free/calloc/memalign`, `heap_reset`, `run_constructors`) |

The `.h`/`c…` headers are valid in both C and C++ translation units.
On native builds the same headers resolve to portable definitions
(native string functions come from libc), so one source tree builds
as the native oracle and as the wasm guest.

## Memory layout (wasm32, default `--mem-size 32M`)

- `[0, stack)` — wasm stack (`--stack-first`, `--stack-size`, default
  64 KiB), then static data/bss placed by wasm-ld.
- `[0x100000, 0xF00000)` — uplcxx heap (14 MiB bump + first-fit
  free-list, 16-byte block header; identical layout natively).
- Top of linear memory — wasm2uplc spill region (globals + shadow
  stack); `--mem-size` must match the host `RuntimeCtx` size.
- Grow `--mem-size` (e.g. `64M`) when a guest needs a large WAD/input
  buffer above the heap (the Doom guest places its WAD at 16 MiB).

## Examples

Quake III (`qagame`, pure C99 with its own VM/runtime — `--no-rt`,
plus a tiny shim exporting the host protocol):

```sh
uplcxx/uplccxx q3/game/*.c q3/shim.c \
    -o qagame.flat --std c99 --no-rt -Os \
    -I q3/game -DQ3_VM --export vmMain \
    --export doom_guest_init --export doom_guest_tick \
    --export doom_guest_fb_ptr --export doom_guest_gametic
# shim.c: doom_guest_init(...) { vmInit(); } etc. adapting vmMain
```

C&C: Red Alert (`Vanilla-Conquer`, C++11 — fixed-point engine math
maps onto `Fixed16` whose mul/div match the UPLCrane builtins):

```sh
uplcxx/uplccxx ra/*.cpp ra/*/*.cpp -o ra.flat \
    --std c++11 -O2 -I ra/include \
    --export doom_guest_init --export doom_guest_tick \
    --export doom_guest_fb_ptr --export doom_guest_gametic
```

Generic C++17/20 guest with stats:

```sh
uplcxx/uplccxx guest.cpp -o guest.flat --std c++20 --emit-stats
```

## Tests

```sh
sh uplcxx/tests/run_stress.sh        # C++17 stress guest (templates,
                                     # virtuals/MI, RAII, Fixed16)
sh uplcxx/tests/run_productized.sh   # mixed C99+C++17, <new>/<cstring>/
                                     # <algorithm>/uplcxx_fixed/uplcxx_fb,
                                     # custom exports, -Os, gc-sections
cargo test --release -p wasm2uplc --test cpp_guest
```

Both shell scripts build a native oracle, build the same sources
through `uplccxx`, run them on UPLCrane Tier-2
(`wasm2uplc --example cpp_host`), and require identical
`gametic/checksum/fb_fnv` output.
