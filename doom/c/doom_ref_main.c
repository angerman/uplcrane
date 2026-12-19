/* Native reference host: clang -O2 doom_guest.c + this file -> doom_ref.
 * Loads freedoom1.wad, inits the guest, runs N tics (default 2000, the
 * DEMO1 attract sequence), prints gametic / fb size / fb SHA-256.
 * Options: --tics=N  --ppm=PATH (dump 320x200 RGB PPM, alpha dropped)
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>

void doom_guest_init(const void *wad_ptr, int wad_len);
void doom_guest_tick(int tic_num);
void *doom_guest_fb_ptr(void);
int doom_guest_gametic(void);

/* --- SHA-256 (self-contained, FIPS 180-4) --- */
typedef struct { uint32_t h[8]; uint64_t len; unsigned char buf[64]; size_t n; } sha256_t;
static const uint32_t K256[64] = {
 0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,
 0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
 0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,
 0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
 0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,
 0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
 0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,
 0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2};
#define RR(x,n) (((x)>>(n))|((x)<<(32-(n))))
static void sha_block(sha256_t *c, const unsigned char *p) {
    uint32_t w[64];
    for (int i = 0; i < 16; i++) w[i] = (uint32_t)p[i*4]<<24 | (uint32_t)p[i*4+1]<<16 | (uint32_t)p[i*4+2]<<8 | p[i*4+3];
    for (int i = 16; i < 64; i++) {
        uint32_t s0 = RR(w[i-15],7) ^ RR(w[i-15],18) ^ (w[i-15]>>3);
        uint32_t s1 = RR(w[i-2],17) ^ RR(w[i-2],19) ^ (w[i-2]>>10);
        w[i] = w[i-16] + s0 + w[i-7] + s1;
    }
    uint32_t a=c->h[0],b=c->h[1],cc=c->h[2],d=c->h[3],e=c->h[4],f=c->h[5],g=c->h[6],h=c->h[7];
    for (int i = 0; i < 64; i++) {
        uint32_t S1 = RR(e,6)^RR(e,11)^RR(e,25), ch = (e&f)^(~e&g);
        uint32_t t1 = h + S1 + ch + K256[i] + w[i];
        uint32_t S0 = RR(a,2)^RR(a,13)^RR(a,22), mj = (a&b)^(a&cc)^(b&cc);
        uint32_t t2 = S0 + mj;
        h=g; g=f; f=e; e=d+t1; d=cc; cc=b; b=a; a=t1+t2;
    }
    c->h[0]+=a;c->h[1]+=b;c->h[2]+=cc;c->h[3]+=d;c->h[4]+=e;c->h[5]+=f;c->h[6]+=g;c->h[7]+=h;
}
static void sha256(const unsigned char *data, size_t len, unsigned char out[32]) {
    sha256_t c = {{0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19}, len, {0}, 0};
    size_t full = len & ~63u;
    for (size_t i = 0; i < full; i += 64) sha_block(&c, data + i);
    size_t rem = len - full;
    memcpy(c.buf, data + full, rem); c.n = rem;
    c.buf[c.n++] = 0x80;
    if (c.n > 56) { while (c.n < 64) c.buf[c.n++] = 0; sha_block(&c, c.buf); c.n = 0; }
    while (c.n < 56) c.buf[c.n++] = 0;
    uint64_t bits = (uint64_t)len * 8;
    for (int i = 7; i >= 0; i--) c.buf[56 + (7 - i)] = (unsigned char)(bits >> (i * 8));
    sha_block(&c, c.buf);
    for (int i = 0; i < 8; i++) { out[i*4]=(unsigned char)(c.h[i]>>24); out[i*4+1]=(unsigned char)(c.h[i]>>16); out[i*4+2]=(unsigned char)(c.h[i]>>8); out[i*4+3]=(unsigned char)c.h[i]; }
}

int main(int argc, char **argv) {
    const char *wad_path = "doom/assets/freedoom1.wad";
    int tics = 2000;
    const char *ppm_path = NULL;
    for (int i = 1; i < argc; i++) {
        if (!strncmp(argv[i], "--tics=", 7)) tics = atoi(argv[i] + 7);
        else if (!strncmp(argv[i], "--ppm=", 6)) ppm_path = argv[i] + 6;
        else wad_path = argv[i];
    }
    FILE *f = fopen(wad_path, "rb");
    if (!f) { fprintf(stderr, "cannot open %s\n", wad_path); return 1; }
    fseek(f, 0, SEEK_END); long wlen = ftell(f); fseek(f, 0, SEEK_SET);
    unsigned char *wad = malloc(wlen);
    if (!wad || fread(wad, 1, wlen, f) != (size_t)wlen) { fprintf(stderr, "read %s failed\n", wad_path); return 1; }
    fclose(f);

    doom_guest_init(wad, (int)wlen);
    for (int t = 1; t <= tics; t++) doom_guest_tick(t);

    const unsigned char *fb = doom_guest_fb_ptr();
    const int fb_size = 320 * 200 * 4;
    unsigned char digest[32];
    sha256(fb, fb_size, digest);
    printf("wad=%s wad_len=%ld\n", wad_path, wlen);
    printf("tics=%d gametic=%d\n", tics, doom_guest_gametic());
    printf("fb_size=%d fb_ptr=%p\n", fb_size, (void *)fb);
    printf("fb_sha256=");
    for (int i = 0; i < 32; i++) printf("%02x", digest[i]);
    printf("\n");

    if (ppm_path) {
        FILE *o = fopen(ppm_path, "wb");
        if (!o) { fprintf(stderr, "cannot write %s\n", ppm_path); return 1; }
        fprintf(o, "P6\n320 200\n255\n");
        for (int i = 0; i < 320 * 200; i++) fwrite(fb + i * 4, 1, 3, o);
        fclose(o);
        printf("ppm=%s\n", ppm_path);
    }
    return 0;
}
