/* Deterministic pure-doom guest for uplcrane-v2 / wasm2uplc (Wave 1).
 *
 * One TU compiled two ways from the same source:
 *   - native:  clang -O2 doom/c/doom_guest.c doom/c/doom_ref_main.c -> doom_ref
 *   - wasm32:  clang --target=wasm32 -nostdlib -fno-builtin -> doom_guest.wasm
 *
 * No libc/POSIX I/O in the wasm build: print/exit are no-ops, time is a pure
 * function of the host-supplied tic, and file I/O reads the in-memory WAD
 * the host placed at wad_ptr (Wave 2: guest 16 MiB offset; see README for
 * the freedoom1.wad size vs 32 MiB linear-memory arithmetic).
 *
 * Exports (wasm): doom_guest_init(wad_ptr, wad_len), doom_guest_tick(tic),
 * doom_guest_fb_ptr() -> 320x200 RGBA fb, doom_guest_gametic(),
 * doom_guest_sound_ptr() -> 2048-byte s16 stereo 11025 Hz mix buffer,
 * doom_guest_key_down(key), doom_guest_key_up(key).
 */
/* Compiler-provided types only: no libc headers exist in the wasm32
 * -nostdlib build (and nix clang's resource headers are not on its
 * default search path), so stddef/stdint includes would fail there. */
typedef __SIZE_TYPE__ size_t;
typedef __UINTPTR_TYPE__ uintptr_t;
typedef __UINT32_TYPE__ uint32_t;
typedef __INT64_TYPE__ int64_t;
#ifndef NULL
#define NULL ((void *)0)
#endif

#define DOOM_IMPLEMENTATION
#include "../third_party/PureDOOM.h"

extern int gametic; /* defined by the implementation included above */

/* ------------------------------------------------------------------ */
/* Small self-contained helpers (no libc names reused except under     */
/* wasm32, where -nostdlib leaves memcpy/memset/... to this TU).     */
/* ------------------------------------------------------------------ */
static int g_streq(const char *a, const char *b) {
    while (*a && *a == *b) { a++; b++; }
    return *a == *b;
}
static int g_suf(const char *s, const char *suffix) {
    size_t ls = 0, lf = 0;
    while (s[ls]) ls++;
    while (suffix[lf]) lf++;
    if (ls < lf) return 0;
    s += ls - lf;
    while (*s && *s == *suffix) { s++; suffix++; }
    return *s == *suffix;
}
static void g_memcpy(void *d, const void *s, size_t n) {
    unsigned char *dd = d; const unsigned char *ss = s;
    while (n--) *dd++ = *ss++;
}
static void g_memset(void *d, int v, size_t n) {
    unsigned char *dd = d;
    while (n--) *dd++ = (unsigned char)v;
}

#ifdef __wasm32__
void *memcpy(void *d, const void *s, size_t n) { g_memcpy(d, s, n); return d; }
void *memset(void *d, int v, size_t n) { g_memset(d, v, n); return d; }
void *memmove(void *d, const void *s, size_t n) {
    unsigned char *dd = d; const unsigned char *ss = s;
    if (dd < ss) while (n--) *dd++ = *ss++;
    else { dd += n; ss += n; while (n--) *--dd = *--ss; }
    return d;
}
int memcmp(const void *a, const void *b, size_t n) {
    const unsigned char *x = a, *y = b;
    while (n--) { if (*x != *y) return (int)*x - (int)*y; x++; y++; }
    return 0;
}
#endif

/* ------------------------------------------------------------------ */
/* Deterministic bump + first-fit free-list allocator.                 */
/* wasm32: heap is the fixed guest range [0x100000, 0xF00000), i.e.    */
/* below the 16 MiB WAD slot and above wasm-ld data/stack (build      */
/* script uses -z stack-size + --stack-first; stats check the data    */
/* end). Native: a static array, identical block layout/sizes.        */
/* ------------------------------------------------------------------ */
#ifdef __wasm32__
#define G_HEAP_BASE ((unsigned char *)(uintptr_t)0x100000u)
#define G_HEAP_SIZE (0xF00000u - 0x100000u)
#else
static unsigned char g_heap[14 * 1024 * 1024];
#define G_HEAP_BASE g_heap
#define G_HEAP_SIZE ((unsigned int)sizeof(g_heap))
#endif

#define G_HDR 16u
#define G_NIL 0xFFFFFFFFu
typedef struct { uint32_t size, next, is_free, pad; } g_block_t;

static uint32_t g_bump;
static uint32_t g_free_head = G_NIL;

static unsigned char *g_heap_base(void) {
#ifdef __wasm32__
    return G_HEAP_BASE;
#else
    return g_heap;
#endif
}
static g_block_t *g_blk(uint32_t off) {
    return (g_block_t *)(void *)(g_heap_base() + off);
}
static uint32_t g_align(uint32_t n) { return (n + 7u) & ~7u; }

static void *g_malloc(int size) {
    if (size <= 0) return NULL;
    uint32_t need = g_align((uint32_t)size + G_HDR);
    uint32_t off = g_free_head, prev = G_NIL;
    while (off != G_NIL) {
        g_block_t *b = g_blk(off);
        if (b->size >= need) {
            if (b->size >= need + 32u) { /* split tail back to free list */
                uint32_t rem = off + need;
                g_block_t *r = g_blk(rem);
                r->size = b->size - need; r->is_free = 1;
                /* splice remainder in place of b */
                r->next = b->next; b->size = need;
                if (prev == G_NIL) g_free_head = rem; else g_blk(prev)->next = rem;
            } else {
                if (prev == G_NIL) g_free_head = b->next; else g_blk(prev)->next = b->next;
            }
            b->is_free = 0; b->next = G_NIL;
            return (void *)(g_heap_base() + off + G_HDR);
        }
        prev = off; off = b->next;
    }
    if (g_bump + need > G_HEAP_SIZE) return NULL;
    off = g_bump; g_bump += need;
    g_block_t *b = g_blk(off);
    b->size = need; b->is_free = 0; b->next = G_NIL; b->pad = 0;
    return (void *)(g_heap_base() + off + G_HDR);
}
static void g_free(void *p) {
    if (!p) return;
    uint32_t off = (uint32_t)((unsigned char *)p - g_heap_base() - G_HDR);
    g_block_t *b = g_blk(off);
    b->is_free = 1; b->next = g_free_head; g_free_head = off;
}

/* ------------------------------------------------------------------ */
/* PureDOOM platform callbacks.                                        */
/* ------------------------------------------------------------------ */
static const unsigned char *g_wad;
static int g_wad_len;
static volatile int g_tic;

typedef struct { int used, pos, is_sink; } g_file_t;
static g_file_t g_files[16];

static void g_print(const char *str) { (void)str; }

#ifdef __wasm32__
static void g_exit(int code) { (void)code; for (;;) { } }
#else
extern void abort(void);
static void g_exit(int code) { (void)code; abort(); } /* native ref: fail loud */
#endif

static void g_gettime(int *sec, int *usec) {
    /* Spec: ms = tic * 1000 / 35, split into sec/usec. */
    int ms = (int)(((int64_t)g_tic * 1000) / 35);
    *sec = ms / 1000;
    *usec = (ms % 1000) * 1000;
}

static char *g_getenv(const char *var) {
    if (g_streq(var, "DOOMWADDIR") || g_streq(var, "HOME")) return (char *)".";
    return NULL;
}

static void *g_open(const char *filename, const char *mode) {
    int sink = 0;
    if (mode) { const char *m = mode; while (*m) { if (*m == 'w' || *m == 'a') sink = 1; m++; } }
    if (!sink) {
        /* Serves IdentifyVersion's shareware probe "./doom1.wad" (and any
         * path ending in freedoom1.wad) from the host-supplied WAD. All
         * other probes fail, so the engine selects shareware mode and
         * loads this IWAD. */
        if (!g_suf(filename, "doom1.wad")) return NULL;
    }
    for (int i = 0; i < 16; i++) {
        if (!g_files[i].used) {
            g_files[i].used = 1; g_files[i].pos = 0; g_files[i].is_sink = sink;
            return &g_files[i];
        }
    }
    return NULL;
}
static void g_close(void *h) { if (h) ((g_file_t *)h)->used = 0; }
static int g_read(void *h, void *buf, int count) {
    g_file_t *f = h;
    if (!f || f->is_sink || count <= 0) return 0;
    int avail = g_wad_len - f->pos;
    if (avail <= 0) return 0;
    if (count > avail) count = avail;
#ifdef __wasm32__
    memcpy(buf, g_wad + f->pos, (size_t)count);
#else
    g_memcpy(buf, g_wad + f->pos, (size_t)count);
#endif
    f->pos += count;
    return count;
}
static int g_write(void *h, const void *buf, int count) {
    (void)buf; g_file_t *f = h;
    if (!f) return 0;
    if (f->is_sink) { f->pos += count; return count; }
    return 0;
}
static int g_seek(void *h, int offset, doom_seek_t origin) {
    g_file_t *f = h;
    if (!f) return -1;
    long base = origin == DOOM_SEEK_END ? g_wad_len : origin == DOOM_SEEK_CUR ? f->pos : 0;
    long np = base + offset;
    if (np < 0) np = 0;
    f->pos = (int)np;
    return 0;
}
static int g_tell(void *h) { g_file_t *f = h; return f ? f->pos : -1; }
static int g_eof(void *h) {
    g_file_t *f = h;
    if (!f || f->is_sink) return 0;
    return f->pos >= g_wad_len;
}

/* ------------------------------------------------------------------ */
/* Exports.                                                            */
/* ------------------------------------------------------------------ */
static char *g_argv[] = { (char *)"doom", NULL };
static const unsigned char *g_fb;
extern int mb_used; /* zone size selector defined by the implementation */

void doom_guest_init(const void *wad_ptr, int wad_len) {
    g_wad = (const unsigned char *)wad_ptr;
    g_wad_len = wad_len;
    g_tic = 0;
    g_bump = 0; g_free_head = G_NIL;
    for (int i = 0; i < 16; i++) g_files[i].used = 0;
    /* Pin the zone to the 32-bit size (6 MiB via mb_used=6) on every host
     * so native 64-bit and wasm32 allocation layouts are identical. */
    mb_used = 6;
    doom_set_print(g_print);
    doom_set_malloc(g_malloc, g_free);
    doom_set_file_io(g_open, g_close, g_read, g_write, g_seek, g_tell, g_eof);
    doom_set_gettime(g_gettime);
    doom_set_exit(g_exit);
    doom_set_getenv(g_getenv);
    doom_set_resolution(320, 200);
    doom_init(1, g_argv, 0);
}

/* Keyboard wrappers (PureDOOM doom_key_down/up -> ev_keydown/ev_keyup
 * events). Exported so interactive hosts (uplc-doom) can inject keys;
 * the headless DEMO1 path never calls them, so parity is unaffected.
 * `key` uses the PureDOOM doom_key_t values (ASCII for printable keys,
 * 0xac..0xaf for arrows, 0x80+n scancodes for modifiers/F-keys). */
void doom_guest_key_down(int key) { doom_key_down((doom_key_t)key); }

void doom_guest_key_up(int key) { doom_key_up((doom_key_t)key); }

void doom_guest_tick(int tic_num) {
    g_tic = tic_num;
    /* doom_force_update() runs exactly one singletics D_DoomLoop tic.
     * doom_update() would loop on I_GetTime() deltas, whose sec/usec
     * quantisation (usec*35/1e6) drops/duplicates tics irregularly;
     * force_update makes host tic N == engine gametic step N,
     * deterministically on native and wasm alike. doom_gettime above
     * still follows the specified tic*1000/35 formula. */
    doom_force_update();
}

void *doom_guest_fb_ptr(void) {
    g_fb = doom_get_framebuffer(4); /* RGBA expansion of the 320x200 fb */
    return (void *)g_fb;
}

int doom_guest_gametic(void) { return gametic; }

/* PureDOOM mixes 512 stereo s16 frames @ 11025 Hz (2048 bytes) per call
 * into its static mixbuffer and returns a pointer to it. Sound is
 * initialised by doom_init (I_InitSound via I_Init, S_Init with the
 * default snd_SfxVolume=15, no nosfxparm in g_argv), and I_UpdateSound
 * is only called from here (the in-loop call is #if 0'd out), so the
 * mix is driven solely by host sound_ptr() polls. Mixing touches only
 * the sound channels/mixbuffer, never gametic or the framebuffer. */
void *doom_guest_sound_ptr(void) {
    return (void *)doom_get_sound_buffer();
}

void doom_guest_key_down(int key) { doom_key_down((doom_key_t)key); }
void doom_guest_key_up(int key) { doom_key_up((doom_key_t)key); }
