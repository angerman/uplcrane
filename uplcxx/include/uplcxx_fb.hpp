// uplcxx_fb.hpp — framebuffer blits + hashing for wasm32 guests.
//
// Fb8 is 8-bit palette-indexed pixels (the wasm2uplc host protocol
// framebuffer: 320x200 by default); FbRgba is RGBA8888. Both support
// clipped fill_rect/put_pixel, and blit_pal8_to_rgba converts a
// palette surface through a 256-entry Rgba palette. Hash helpers
// (FNV-1a 32 and a header-only SHA-256) are provided for checksums
// and deterministic lockstep verification.
//
// Guest ABI: mark the entry points with UPLCXX_GUEST_ABI so they get
// C linkage + default visibility in the linked wasm:
//
//   UPLCXX_GUEST_ABI void doom_guest_init(const void *wad, int len) { ... }
//   UPLCXX_GUEST_ABI int doom_guest_tick(int tic) { ... }
//   UPLCXX_GUEST_ABI void *doom_guest_fb_ptr() { ... }
//   UPLCXX_GUEST_ABI int doom_guest_gametic() { ... }
#pragma once

#include <cstdint>
#include <cstddef>
#include <cstring>

#ifndef UPLCXX_GUEST_ABI
#define UPLCXX_GUEST_ABI extern "C"
#endif

namespace uplcxx {

inline constexpr int kFbDefaultW = 320;
inline constexpr int kFbDefaultH = 200;

struct Rgba {
    uint8_t r, g, b, a;
};

// 8-bit palette-indexed surface. `stride` is in pixels (0 => w).
struct Fb8 {
    uint8_t *data;
    int w, h, stride;

    Fb8() : data(nullptr), w(0), h(0), stride(0) {}
    Fb8(uint8_t *d, int w_, int h_, int stride_ = 0)
        : data(d), w(w_), h(h_), stride(stride_ != 0 ? stride_ : w_) {}

    void clear(uint8_t v) {
        for (int y = 0; y < h; y++)
            std::memset(data + (size_t)y * (size_t)stride, v, (size_t)w);
    }
    void put(int x, int y, uint8_t v) {
        if (x >= 0 && x < w && y >= 0 && y < h)
            data[(size_t)y * (size_t)stride + (size_t)x] = v;
    }
    uint8_t get(int x, int y) const {
        if (x >= 0 && x < w && y >= 0 && y < h)
            return data[(size_t)y * (size_t)stride + (size_t)x];
        return 0;
    }
    void fill_rect(int x, int y, int rw, int rh, uint8_t v) {
        int x0 = x < 0 ? 0 : x;
        int y0 = y < 0 ? 0 : y;
        int x1 = x + rw > w ? w : x + rw;
        int y1 = y + rh > h ? h : y + rh;
        for (int yy = y0; yy < y1; yy++)
            std::memset(data + (size_t)yy * (size_t)stride + (size_t)x0, v,
                        (size_t)(x1 - x0));
    }
};

// RGBA8888 surface (4 bytes/pixel, R first). `stride` is in pixels.
struct FbRgba {
    uint8_t *data;
    int w, h, stride;

    FbRgba() : data(nullptr), w(0), h(0), stride(0) {}
    FbRgba(uint8_t *d, int w_, int h_, int stride_ = 0)
        : data(d), w(w_), h(h_), stride(stride_ != 0 ? stride_ : w_) {}

    void clear(Rgba c) { fill_rect(0, 0, w, h, c); }
    void put(int x, int y, Rgba c) {
        if (x >= 0 && x < w && y >= 0 && y < h) {
            uint8_t *p = data + ((size_t)y * (size_t)stride + (size_t)x) * 4u;
            p[0] = c.r;
            p[1] = c.g;
            p[2] = c.b;
            p[3] = c.a;
        }
    }
    Rgba get(int x, int y) const {
        Rgba c{0, 0, 0, 0};
        if (x >= 0 && x < w && y >= 0 && y < h) {
            const uint8_t *p =
                data + ((size_t)y * (size_t)stride + (size_t)x) * 4u;
            c.r = p[0];
            c.g = p[1];
            c.b = p[2];
            c.a = p[3];
        }
        return c;
    }
    void fill_rect(int x, int y, int rw, int rh, Rgba c) {
        int x0 = x < 0 ? 0 : x;
        int y0 = y < 0 ? 0 : y;
        int x1 = x + rw > w ? w : x + rw;
        int y1 = y + rh > h ? h : y + rh;
        for (int yy = y0; yy < y1; yy++) {
            uint8_t *p =
                data + ((size_t)yy * (size_t)stride + (size_t)x0) * 4u;
            for (int xx = x0; xx < x1; xx++) {
                p[0] = c.r;
                p[1] = c.g;
                p[2] = c.b;
                p[3] = c.a;
                p += 4;
            }
        }
    }
};

// Convert a palette surface to RGBA8888 through `palette` (256
// entries), 1:1 at the origin, clipped to the intersection.
inline void blit_pal8_to_rgba(const Fb8 &src, const Rgba *palette,
                              FbRgba &dst) {
    int w = src.w < dst.w ? src.w : dst.w;
    int h = src.h < dst.h ? src.h : dst.h;
    for (int y = 0; y < h; y++) {
        const uint8_t *s = src.data + (size_t)y * (size_t)src.stride;
        uint8_t *d = dst.data + (size_t)y * (size_t)dst.stride * 4u;
        for (int x = 0; x < w; x++) {
            Rgba c = palette[s[x]];
            d[0] = c.r;
            d[1] = c.g;
            d[2] = c.b;
            d[3] = c.a;
            d += 4;
        }
    }
}

// FNV-1a 32-bit hash (offset basis / prime as in the doom protocol).
inline uint32_t fnv1a32(const uint8_t *data, size_t n,
                        uint32_t h = 2166136261u) {
    for (size_t i = 0; i < n; i++) {
        h ^= data[i];
        h *= 16777619u;
    }
    return h;
}

// Header-only SHA-256 (FIPS 180-4). Streaming context + one-shot.
struct Sha256 {
    uint32_t state[8];
    uint64_t bitlen;
    uint8_t buf[64];
    uint32_t buflen;

    void init() {
        state[0] = 0x6a09e667u;
        state[1] = 0xbb67ae85u;
        state[2] = 0x3c6ef372u;
        state[3] = 0xa54ff53au;
        state[4] = 0x510e527fu;
        state[5] = 0x9b05688cu;
        state[6] = 0x1f83d9abu;
        state[7] = 0x5be0cd19u;
        bitlen = 0;
        buflen = 0;
    }

    void update(const uint8_t *data, size_t len) {
        for (size_t i = 0; i < len; i++) {
            buf[buflen++] = data[i];
            if (buflen == 64) {
                transform(buf);
                bitlen += 512;
                buflen = 0;
            }
        }
    }

    void final(uint8_t out[32]) {
        uint32_t i = buflen;
        if (buflen < 56) {
            buf[i++] = 0x80u;
            while (i < 56)
                buf[i++] = 0x00u;
        } else {
            buf[i++] = 0x80u;
            while (i < 64)
                buf[i++] = 0x00u;
            transform(buf);
            std::memset(buf, 0, 56);
        }
        bitlen += (uint64_t)buflen * 8u;
        buf[63] = (uint8_t)(bitlen);
        buf[62] = (uint8_t)(bitlen >> 8);
        buf[61] = (uint8_t)(bitlen >> 16);
        buf[60] = (uint8_t)(bitlen >> 24);
        buf[59] = (uint8_t)(bitlen >> 32);
        buf[58] = (uint8_t)(bitlen >> 40);
        buf[57] = (uint8_t)(bitlen >> 48);
        buf[56] = (uint8_t)(bitlen >> 56);
        transform(buf);
        for (i = 0; i < 4; i++) {
            for (uint32_t j = 0; j < 8; j++) {
                out[i + (j * 4)] = (uint8_t)((state[j] >> (24 - i * 8)) & 0xffu);
            }
        }
    }

  private:
    static uint32_t rotr(uint32_t x, uint32_t n) { return (x >> n) | (x << (32 - n)); }

    void transform(const uint8_t block[64]) {
        static const uint32_t K[64] = {
            0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u, 0x3956c25bu,
            0x59f111f1u, 0x923f82a4u, 0xab1c5ed5u, 0xd807aa98u, 0x12835b01u,
            0x243185beu, 0x550c7dc3u, 0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u,
            0xc19bf174u, 0xe49b69c1u, 0xefbe4786u, 0x0fc19dc6u, 0x240ca1ccu,
            0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau, 0x983e5152u,
            0xa831c66du, 0xb00327c8u, 0xbf597fc7u, 0xc6e00bf3u, 0xd5a79147u,
            0x06ca6351u, 0x14292967u, 0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu,
            0x53380d13u, 0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u,
            0xa2bfe8a1u, 0xa81a664bu, 0xc24b8b70u, 0xc76c51a3u, 0xd192e819u,
            0xd6990624u, 0xf40e3585u, 0x106aa070u, 0x19a4c116u, 0x1e376c08u,
            0x2748774cu, 0x34b0bcb5u, 0x391c0cb3u, 0x4ed8aa4au, 0x5b9cca4fu,
            0x682e6ff3u, 0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u,
            0x90befffau, 0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u};
        uint32_t m[64];
        uint32_t a, b, c, d, e, f, g, h;
        for (uint32_t i = 0, j = 0; i < 16; i++, j += 4)
            m[i] = ((uint32_t)block[j] << 24) | ((uint32_t)block[j + 1] << 16) |
                   ((uint32_t)block[j + 2] << 8) | (uint32_t)block[j + 3];
        for (uint32_t i = 16; i < 64; i++) {
            uint32_t s0 = rotr(m[i - 15], 7) ^ rotr(m[i - 15], 18) ^ (m[i - 15] >> 3);
            uint32_t s1 = rotr(m[i - 2], 17) ^ rotr(m[i - 2], 19) ^ (m[i - 2] >> 10);
            m[i] = m[i - 16] + s0 + m[i - 7] + s1;
        }
        a = state[0]; b = state[1]; c = state[2]; d = state[3];
        e = state[4]; f = state[5]; g = state[6]; h = state[7];
        for (uint32_t i = 0; i < 64; i++) {
            uint32_t S1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
            uint32_t ch = (e & f) ^ (~e & g);
            uint32_t t1 = h + S1 + ch + K[i] + m[i];
            uint32_t S0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
            uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
            uint32_t t2 = S0 + maj;
            h = g; g = f; f = e; e = d + t1;
            d = c; c = b; b = a; a = t1 + t2;
        }
        state[0] += a; state[1] += b; state[2] += c; state[3] += d;
        state[4] += e; state[5] += f; state[6] += g; state[7] += h;
    }
};

inline void sha256(const uint8_t *data, size_t n, uint8_t out[32]) {
    Sha256 ctx;
    ctx.init();
    ctx.update(data, n);
    ctx.final(out);
}

} // namespace uplcxx
