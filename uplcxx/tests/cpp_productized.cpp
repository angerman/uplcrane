// cpp_productized.cpp — productized uplccxx guest: standard
// freestanding headers + mixed C99 TU, built with:
//   uplccxx productized_c.c cpp_productized.cpp -o out.flat \
//       --export doom_guest_init --export doom_guest_tick \
//       --export doom_guest_fb_ptr --export doom_guest_gametic \
//       --export uplc_extra_probe -Os --gc-sections
//
// Exercises <new> (placement new, std::nothrow, std::align_val_t),
// <cstdint>, <cstddef>, <cstring>, <string.h>, <algorithm>,
// <limits.h>/<climits>, uplcxx_fixed.hpp (Fixed16 incl. saturating
// FixedDiv16 semantics), uplcxx_fb.hpp (Fb8/FbRgba blits, FNV-1a,
// SHA-256), and the C99 helper in productized_c.c. Exports the
// doom_guest_* host protocol plus uplc_extra_probe (custom export).
// All checksum math is integer-only: bit-identical native vs
// UPLCrane Tier-2. Native oracle: cpp_productized_main.cpp.
#include "uplcxx_rt.hpp"
#include <new>
#include <cstdint>
#include <cstddef>
#include <cstring>
#include <string.h>
#include <algorithm>
#include <limits.h>
#include <climits>
#include "uplcxx_fixed.hpp"
#include "uplcxx_fb.hpp"

extern "C" int uplc_c_probe(int seed);

// ---------------------------------------------------------------- checksum
static uint32_t g_checksum;
static void mix(int32_t v) {
    g_checksum = g_checksum * 2654435761u ^ (uint32_t)v;
}
static void mix_u(uint32_t v) {
    g_checksum = g_checksum * 2654435761u ^ v;
}

// ------------------------------------------------------------ header checks
static_assert(INT32_MAX == 2147483647, "INT32_MAX");
static_assert(UINT32_MAX == 4294967295U, "UINT32_MAX");
static_assert(CHAR_BIT == 8, "CHAR_BIT");
static_assert(INT_MAX == 2147483647, "INT_MAX");
static_assert(INT_MIN == -2147483647 - 1, "INT_MIN");
static_assert(Fixed16::from_int(3).raw() == (3 << 16), "from_int");
static_assert((Fixed16::from_int(2) * Fixed16::from_int(3)).to_int() == 6,
              "FixedMul16 semantics");
static_assert(Fixed16::div(Fixed16::from_int(1), Fixed16::from_raw(0)).raw() ==
                  INT32_MAX,
              "FixedDiv16 saturates on zero divisor");
static_assert(Fixed16::div(Fixed16::from_int(-1), Fixed16::from_raw(0)).raw() ==
                  INT32_MIN,
              "FixedDiv16 saturates negative on zero divisor");
static_assert(Fixed16::div(Fixed16::from_raw(0), Fixed16::from_raw(0)).raw() ==
                  INT32_MAX,
              "FixedDiv16 0/0 saturates positive (matches builtin)");
static_assert(Fixed16::lerp(Fixed16::from_int(0), Fixed16::from_int(10),
                            Fixed16::from_raw(0x8000))
                      .to_int() == 5,
              "lerp midpoint");

// Global-constructor probe: runs via __wasm_call_ctors on wasm32,
// via host CRT natively; the checksum proves it ran exactly once.
struct GlobalProbe {
    int32_t magic;
    GlobalProbe() : magic(0x50524f44) { magic += 3; }
};
static GlobalProbe g_probe;

struct alignas(16) Aligned16 {
    int32_t v[4];
};
struct alignas(32) Aligned32 {
    int32_t v[8];
};
struct OffsetProbe {
    char a;
    int32_t b;
};

static void feature_checks() {
    mix(g_probe.magic);

    // <algorithm>: min/max/clamp/swap (+ Fixed16 via operator<).
    int32_t a = 17, b = 42;
    mix(std::min(a, b));                  // 17
    mix(std::max(a, b));                  // 42
    mix(std::clamp(100, 0, 50));          // 50
    mix(std::clamp(-5, 0, 50));           // 0
    mix(std::clamp(25, 0, 50));           // 25
    std::swap(a, b);
    mix(a * 1000 + b);                    // 42017
    mix(std::min(Fixed16::from_int(3), Fixed16::from_int(9)).raw());

    // uplcxx_fixed.hpp named ops + saturating division edges.
    Fixed16 f = Fixed16::from_int(7) / Fixed16::from_int(2); // 3.5
    mix(f.raw());
    mix((f * Fixed16::from_int(4)).raw()); // 14.0
    mix(Fixed16::abs(Fixed16::from_int(-3)).raw());
    mix(Fixed16::min(Fixed16::from_int(2), Fixed16::from_int(9)).raw());
    mix(Fixed16::max(Fixed16::from_int(2), Fixed16::from_int(9)).raw());
    mix(Fixed16::lerp(Fixed16::from_int(0), Fixed16::from_int(100),
                      Fixed16::from_raw(0x4000))
            .raw()); // 25.0
    mix(Fixed16::div(Fixed16::from_int(1), Fixed16::from_raw(0)).raw());
    mix(Fixed16::div(Fixed16::from_int(-1), Fixed16::from_raw(0)).raw());
    mix(Fixed16::div(Fixed16::from_raw(123456), Fixed16::from_raw(0)).raw());
    mix(Fixed16::add(Fixed16::from_int(1), Fixed16::from_int(2)).to_int());
    mix(Fixed16::sub(Fixed16::from_int(5), Fixed16::from_int(8)).to_int());

    // <limits.h>/<climits> + <cstddef> offsetof. (std:: spellings of
    // the climits constants are shadowed by the C macros here, same
    // as with the host headers — use the macro names.)
    mix(INT_MAX);
    mix((int32_t)UINT_MAX); // -1 (wrapping cast, deterministic)
    mix(CHAR_BIT);
    mix(SHRT_MIN);
    mix(SHRT_MAX);
    mix(UCHAR_MAX);
    mix((int32_t)offsetof(OffsetProbe, b));

    // <cstring> (std::) and <string.h> (::) memory/string ops.
    char buf[32];
    std::memset(buf, 0, sizeof(buf));
    std::memcpy(buf, "uplcxx!", 7);
    mix((int32_t)std::strlen(buf)); // 7
    mix(std::strcmp(buf, "uplcxx!") == 0 ? 111 : -111);
    mix(std::strncmp(buf, "uplc", 4) == 0 ? 222 : -222);
    const char *xp = std::strchr(buf, 'x');
    mix(xp ? (int32_t)(xp - buf) : -1); // 3
    mix((int32_t)::strlen("abc"));      // 3
    mix(::strcmp("aa", "ab") < 0 ? 333 : -333);
    char dst[16];
    ::strcpy(dst, "hi");
    mix(dst[1]); // 'i'
    ::strncpy(dst + 2, "z", 2); // dst[2]='z', dst[3]=0 (padding)
    mix((uint8_t)dst[2] * 256 + (uint8_t)dst[3]);
    mix(std::memcmp("abcd", "abce", 4) < 0 ? 444 : -444);
    unsigned char mv[8];
    std::memcpy(mv, "abcd", 4);
    std::memmove(mv + 2, mv, 4);
    mix(mv[2]); // 'a'
    mix(mv[5]); // 'd'

    // <new>: placement new, std::nothrow new, align_val_t new.
    alignas(16) unsigned char storage[64];
    Aligned16 *al = new (storage) Aligned16{{1, 2, 3, 4}};
    mix(((uintptr_t)al & 15u) == 0 ? 555 : -555);
    mix(al->v[2]); // 3
    al->~Aligned16();
    Aligned32 *big = new Aligned32();
    mix(((uintptr_t)big & 31u) == 0 ? 666 : -666);
    big->v[7] = 77;
    mix(big->v[7]);
    delete big;
    int32_t *np = new (std::nothrow) int32_t(1234);
    mix(np ? *np : -1);
    delete np;
    int32_t *arr = new int32_t[5];
    for (int32_t i = 0; i < 5; i++)
        arr[i] = i * i;
    mix(arr[4]); // 16
    delete[] arr;

    // uplcxx_fb.hpp: SHA-256 of "abc" is the FIPS 180-4 vector
    // ba7816bf8f01cfea... (first word + last byte mixed in), FNV-1a.
    uint8_t digest[32];
    uplcxx::sha256((const uint8_t *)"abc", 3, digest);
    mix_u(((uint32_t)digest[0] << 24) | ((uint32_t)digest[1] << 16) |
          ((uint32_t)digest[2] << 8) | (uint32_t)digest[3]); // 0xba7816bf
    mix(digest[31]);                                         // 0xad
    mix((int32_t)uplcxx::fnv1a32((const uint8_t *)"uplcxx", 6));

    // Mixed C99 translation unit.
    mix(uplc_c_probe(4242));

    // uplcxx_fb.hpp: palette -> RGBA blit, clear, clipped fill_rect.
    static uplcxx::Rgba palette[256];
    for (int32_t i = 0; i < 256; i++)
        palette[i] = uplcxx::Rgba{(uint8_t)i, (uint8_t)(255 - i),
                                  (uint8_t)(i * 7), (uint8_t)255};
    static uint8_t palpix[16];
    for (int32_t i = 0; i < 16; i++)
        palpix[i] = (uint8_t)(i * 16);
    static uint8_t rgba_buf[16 * 4];
    uplcxx::Fb8 src(palpix, 4, 4);
    uplcxx::FbRgba fbdst(rgba_buf, 4, 4);
    uplcxx::blit_pal8_to_rgba(src, palette, fbdst);
    mix(fbdst.get(1, 2).r); // palpix[9]=144 -> r=144
    mix(fbdst.get(3, 0).g); // palpix[3]=48 -> g=207
    mix((int32_t)uplcxx::fnv1a32(rgba_buf, 64));
    fbdst.clear(uplcxx::Rgba{9, 8, 7, 6});
    mix(fbdst.get(2, 2).b); // 7
    mix((int32_t)uplcxx::fnv1a32(rgba_buf, 64));
    src.fill_rect(-2, -2, 4, 4, 200); // clipped to [0,2)x[0,2)
    mix(src.get(0, 0));               // 200
    mix(src.get(1, 1));               // 200
    mix(src.get(3, 3));               // palpix[15] untouched = 240
}

// --------------------------------------------------------------------- world
static uint8_t *g_fb;
static int32_t g_tic;

UPLCXX_GUEST_ABI void doom_guest_init(const void * /*wad_ptr*/,
                                      int /*wad_len*/) {
    uplcxx::run_constructors();
    uplcxx::heap_reset();
    g_checksum = 2166136261u;
    g_tic = 0;
    feature_checks();
    g_fb = new uint8_t[(size_t)uplcxx::kFbDefaultW * uplcxx::kFbDefaultH];
    std::memset(g_fb, 0,
                (size_t)uplcxx::kFbDefaultW * uplcxx::kFbDefaultH);
}

UPLCXX_GUEST_ABI int doom_guest_tick(int /*tic_num*/) {
    if (!g_fb)
        return 0;
    g_tic++;
    uplcxx::Fb8 fb(g_fb, uplcxx::kFbDefaultW, uplcxx::kFbDefaultH);
    // Sky gradient.
    for (int32_t y = 0; y < fb.h; y += 8)
        fb.fill_rect(0, y, fb.w, 8,
                     (uint8_t)(16 + ((y * 31) & 15)));
    // Lerp-driven cargo rect sweeping the field over 100 tics.
    Fixed16 frac = Fixed16::from_raw((g_tic * 65536) / 100);
    int32_t px = Fixed16::lerp(Fixed16::from_int(8), Fixed16::from_int(264),
                               frac)
                     .to_int();
    int32_t py = Fixed16::lerp(Fixed16::from_int(160), Fixed16::from_int(8),
                               frac)
                     .to_int();
    px = std::clamp(px, 0, fb.w - 24);
    py = std::clamp(py, 0, fb.h - 12);
    fb.fill_rect(px, py, 24, 12, 200);
    fb.fill_rect(px + 4, py + 3, 16, 6, 96);
    mix((int32_t)uplcxx::fnv1a32(g_fb, (size_t)fb.w * (size_t)fb.h));
    mix(px * 1000 + py);
    mix(g_tic);
    return (int32_t)g_checksum;
}

UPLCXX_GUEST_ABI void *doom_guest_fb_ptr() { return (void *)g_fb; }

UPLCXX_GUEST_ABI int doom_guest_gametic() { return g_tic; }

// Custom export (requires --export uplc_extra_probe; harmless extra
// in a default doom-protocol build).
UPLCXX_GUEST_ABI int uplc_extra_probe() {
    return (int32_t)(g_checksum ^ 0x5eed5eedu);
}
