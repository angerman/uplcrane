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

/* ------------------------------------------------------------------ */
/* Deterministic 2-player lockstep netplay (Co-op / Deathmatch).       */
/*                                                                     */
/* doom_guest_init_net(wad_ptr, wad_len, packed_cfg) is a standalone    */
/* alternative to doom_guest_init (call exactly one of them; the      */
/* engine is initialised once via doom_init). packed_cfg layout:       */
/*   bits  0..1  player_slot (0 = P1, 1 = P2; >1 clamps to 1)          */
/*   bit   2     is_deathmatch (0 = Co-op, 1 = Deathmatch)             */
/*   bits  3..5  skill (0..4; out-of-range -> 2 = sk_medium/HMP)       */
/*   bits  6..9  episode (1..3; out-of-range -> 1)                     */
/*   bits 10..13 map (1..9; out-of-range -> 1)                         */
/*                                                                     */
/* doom_guest_net_tick(tic_num, p0_cmd, p1_cmd) -> i32 state           */
/* Each command packs one ticcmd_t into 32 bits:                       */
/*   bits  0..7  forwardmove (int8,  standard range -50..+50)          */
/*   bits  8..15 sidemove    (int8,  standard range -50..+50)          */
/*   bits 16..23 angleturn_hi (int8; angleturn = hi << 8, covering     */
/*                DOOM's exact +-640 / +-1280 turn speeds)             */
/*   bits 24..31 buttons (BT_ATTACK=1, BT_USE=2, BT_CHANGE=4,          */
/*                weapon slot in bits 27..29 = wpn << 3)               */
/* Return value packs live HUD state, byte per field (little-endian):  */
/*   bits  0..7  p0_hp    bits  8..15 p1_hp                             */
/*   bits 16..23 p0_frags bits 24..31 p1_frags                          */
/* where hp = clamp(players[i].mo ? mo->health : players[i].health,   */
/* 0, 255) and frags = clamp(sum_j players[i].frags[j], 0, 255).       */
/*                                                                     */
/* Both peers feed the identical (p0_cmd, p1_cmd) pair per tic, so     */
/* both simulate the identical world; only displayplayer (the local    */
/* slot) differs, giving each peer its own first-person view.          */
/* ------------------------------------------------------------------ */
static void g_unpack_netcmd(int packed, ticcmd_t *cmd, int slot) {
    uint32_t p = (uint32_t)packed;
    cmd->forwardmove = (char)(p & 0xFFu);
    cmd->sidemove = (char)((p >> 8) & 0xFFu);
    cmd->angleturn = (short)(((int)(signed char)((p >> 16) & 0xFFu)) << 8);
    cmd->buttons = (unsigned char)((p >> 24) & 0xFFu);
    cmd->chatchar = 0;
    /* Mirror G_BuildTiccmd so G_Ticker's netgame consistency check
     * compares against the value it stored 12 tics ago on this peer;
     * identical lockstep worlds store identical values. */
    cmd->consistancy = consistancy[slot][gametic % BACKUPTICS];
}

static int g_net_hp(int slot) {
    int hp = players[slot].mo ? players[slot].mo->health : players[slot].health;
    if (hp < 0) hp = 0;
    if (hp > 255) hp = 255;
    return hp;
}
static int g_net_frags(int slot) {
    int f = 0;
    for (int j = 0; j < MAXPLAYERS; j++) f += players[slot].frags[j];
    if (f < 0) f = 0;
    if (f > 255) f = 255;
    return f;
}

/* Deferred level load for init_net (see doom_guest_net_tick). */
static int g_net_pending;
static int g_net_skill, g_net_episode, g_net_map;

void doom_guest_init_net(const void *wad_ptr, int wad_len, int packed_cfg) {
    int slot = (int)((uint32_t)packed_cfg & 3u);
    int is_dm = (int)(((uint32_t)packed_cfg >> 2) & 1u);
    int skill = (int)(((uint32_t)packed_cfg >> 3) & 7u);
    int episode = (int)(((uint32_t)packed_cfg >> 6) & 0xFu);
    int map = (int)(((uint32_t)packed_cfg >> 10) & 0xFu);
    if (slot > 1) slot = 1;
    if (skill > 4) skill = 2; /* default sk_medium (Hurt Me Plenty) */
    if (episode < 1 || episode > 3) episode = 1;
    if (map < 1 || map > 9) map = 1;

    g_wad = (const unsigned char *)wad_ptr;
    g_wad_len = wad_len;
    g_tic = 0;
    g_bump = 0; g_free_head = G_NIL;
    for (int i = 0; i < 16; i++) g_files[i].used = 0;
    mb_used = 6;
    doom_set_print(g_print);
    doom_set_malloc(g_malloc, g_free);
    doom_set_file_io(g_open, g_close, g_read, g_write, g_seek, g_tell, g_eof);
    doom_set_gettime(g_gettime);
    doom_set_exit(g_exit);
    doom_set_getenv(g_getenv);
    doom_set_resolution(320, 200);
    doom_init(1, g_argv, 0);

    /* doom_init left the engine on the title/demo screen as a plain
     * single-player game. Reconfigure it in place as a 2-player
     * netgame; the level itself loads on the first net tick via
     * G_InitNew (G_DoNewGame would reset
     * netgame/playeringame/consoleplayer). G_InitNew calls
     * M_ClearRandom and G_DoLoadLevel, which spawns Co-op players
     * at playerstarts[0..1] (via P_SpawnMapThing) and defers
     * Deathmatch spawns to the first G_Ticker reborn pass
     * (G_DeathMatchSpawnPlayer picks a deathmatchstarts[] spot).
     * No UDP handshake (D_ArbitrateNetStart/TryRunTics) is involved:
     * singletics stays true and doom_guest_net_tick below drives
     * exactly one G_Ticker per lockstep tic. */
    netgame = true;
    netdemo = false;
    demoplayback = false;
    demorecording = false;
    deathmatch = is_dm ? 1 : 0;
    consoleplayer = slot;
    displayplayer = slot;
    playeringame[0] = true;
    playeringame[1] = true;
    playeringame[2] = false;
    playeringame[3] = false;
    ticdup = 1;
    singletics = true;
    for (int i = 0; i < MAXPLAYERS; i++) {
        for (int j = 0; j < BACKUPTICS; j++) {
            g_memset(&netcmds[i][j], 0, sizeof(ticcmd_t));
            consistancy[i][j] = 0;
        }
    }
    for (int j = 0; j < BACKUPTICS; j++)
        g_memset(&localcmds[j], 0, sizeof(ticcmd_t));
    /* Defer the level load to the first doom_guest_net_tick: nesting
     * doom_init + G_InitNew (full P_SetupLevel) inside one top-level
     * host application exhausts the UPLC backend arena (E_OOB trap)
     * on the wasm2uplc guest, while loading inside a tick matches
     * the proven single-player demo flow (G_DoPlayDemo -> G_InitNew
     * during a tick). D_StartTitle (run by doom_init) also leaves
     * advancedemo set; doom_guest_net_tick clears it before the
     * load so the first tic cannot hijack into the title sequence. */
    g_net_skill = skill;
    g_net_episode = episode;
    g_net_map = map;
    g_net_pending = 1;
}

int doom_guest_net_tick(int tic_num, int p0_cmd, int p1_cmd) {
    g_tic = tic_num;
    if (g_net_pending) {
        g_net_pending = 0;
        advancedemo = false;
        gameaction = ga_nothing;
        M_ClearRandom();
        precache = false;
        G_InitNew((skill_t)g_net_skill, g_net_episode, g_net_map);
        precache = true;
        advancedemo = false;
        gameaction = ga_nothing;
        maketic = gametic;
    }
    /* Invariant: ticdup == 1 and maketic == gametic at tic entry, so
     * slot gametic % BACKUPTICS is the buffer G_Ticker reads. */
    maketic = gametic;
    g_unpack_netcmd(p0_cmd, &netcmds[0][gametic % BACKUPTICS], 0);
    g_unpack_netcmd(p1_cmd, &netcmds[1][gametic % BACKUPTICS], 1);
    /* One singletics D_DoomLoop body, minus G_BuildTiccmd: both
     * players' commands come from the lockstep pair above, never
     * from local keyboard state. */
    I_StartTic();
    D_ProcessEvents();
    if (advancedemo)
        D_DoAdvanceDemo();
    M_Ticker();
    G_Ticker();
    gametic++;
    maketic++;
    S_UpdateSounds(players[consoleplayer].mo);
    D_Display();
    /* D_Display -> NetUpdate may build (and discard) localcmds and
     * advance maketic when it sees new time-based tics; restore the
     * invariant so the next injected pair lands in the slot G_Ticker
     * will read. */
    maketic = gametic;
    return (g_net_hp(0) & 0xFF) | ((g_net_hp(1) & 0xFF) << 8)
         | ((g_net_frags(0) & 0xFF) << 16) | ((g_net_frags(1) & 0xFF) << 24);
}
