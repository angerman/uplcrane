// DOOM fullscreen player: real UPLC -> WASM JIT in the browser.
// Fetches doom_guest.flat + freedoom1.wad.gz, compiles the flat
// program live via uplcrane_wasm.wasm (the Rust uplcrane backend
// built for wasm32), instantiates the guest, and renders its
// 320x200 RGBA framebuffer with WebGL.

const WAD_ADDR = 16 * 1024 * 1024;
const FB_W = 320, FB_H = 200;
const $ = (id) => document.getElementById(id);
const statusEl = $('status');

function setStatus(msg) {
  statusEl.textContent = msg;
  document.body.dataset.status = msg || '';
  window.__doomStatus = msg || '';
}
window.addEventListener('error', (e) => setStatus('error: ' + (e.message || e.error)));

// ---------------- Anti-zoom guards (iOS Safari / Android) ----------------
// Gameplay surfaces are Pointer-Events driven, so preventing the touch
// default there blocks double-tap/pinch zoom without breaking controls.
// Top-bar buttons keep their click handlers: `touch-action: none` on the
// buttons plus the rapid-tap guard below stops zoom while single taps
// (and their synthetic clicks) stay reliable.
for (const evName of ['gesturestart', 'gesturechange', 'gestureend']) {
  document.addEventListener(evName, (e) => e.preventDefault(), { passive: false });
}
document.addEventListener('dblclick', (e) => e.preventDefault(), { passive: false });
document.addEventListener('wheel', (e) => { if (e.ctrlKey) e.preventDefault(); }, { passive: false });
document.addEventListener('touchmove', (e) => {
  if (e.touches && e.touches.length > 1) e.preventDefault();
}, { passive: false });
function inGameSurface(t) {
  if (!t || !t.closest) return false;
  return !!t.closest('#touch') || !!t.closest('canvas');
}
document.addEventListener('touchstart', (e) => {
  if (inGameSurface(e.target)) e.preventDefault();
}, { passive: false });
let lastTouchEndMs = 0;
document.addEventListener('touchend', (e) => {
  const t = e.target;
  if (t && t.closest && t.closest('#haptic-sink')) return;
  const now = Date.now();
  const rapid = now - lastTouchEndMs < 350;
  lastTouchEndMs = now;
  if (inGameSurface(t)) { e.preventDefault(); return; }
  const form = t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT');
  if (rapid && !form) e.preventDefault();
}, { passive: false });

async function sha256hex(buf) {
  const digest = await crypto.subtle.digest('SHA-256', buf);
  return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, '0')).join('');
}

async function fetchBytes(url) {
  const resolved = new URL(url, import.meta.url).toString();
  const r = await fetch(resolved);
  if (!r.ok) throw new Error(url + ' -> HTTP ' + r.status);
  return new Uint8Array(await r.arrayBuffer());
}

async function loadWad() {
  // freedoom1.wad.gz inflated natively; fall back to plain .wad.
  try {
    const gz = await fetchBytes('freedoom1.wad.gz');
    const stream = new Blob([gz]).stream().pipeThrough(new DecompressionStream('gzip'));
    return new Uint8Array(await new Response(stream).arrayBuffer());
  } catch (_) {
    return fetchBytes('freedoom1.wad');
  }
}

// Compile flat bytes with the in-browser uplcrane wasm32 compiler.
async function compileFlatInBrowser(flat) {
  const compilerBytes = await fetchBytes('uplcrane_wasm.wasm');
  const mod = await WebAssembly.compile(compilerBytes);
  const inst = await WebAssembly.instantiate(mod, {});
  const cx = inst.exports;
  const ptr = cx.alloc(flat.length);
  new Uint8Array(cx.memory.buffer).set(flat, ptr);
  const t0 = performance.now();
  const outLen = cx.compile_flat(ptr, flat.length);
  const compileMs = performance.now() - t0;
  if (!outLen) {
    const errLen = cx.last_err_len();
    const err = new TextDecoder().decode(
      new Uint8Array(cx.memory.buffer).subarray(cx.last_err_ptr(), cx.last_err_ptr() + errLen));
    throw new Error('uplcrane compile failed: ' + err);
  }
  const guest = new Uint8Array(cx.memory.buffer).slice(cx.out_ptr(), cx.out_ptr() + outLen);
  cx.dealloc(ptr, flat.length);
  return { guest, compileMs };
}

let guestModule = null;
let guestBytes = null;
let wadBytes = null;

async function makeGuest() {
  const t0 = performance.now();
  if (!guestModule) {
    guestModule = await WebAssembly.compile(guestBytes);
    guestBytes = null; // drop raw bytes right after compile (peak RAM)
  }
  const jitMs = performance.now() - t0;
  const inst = await WebAssembly.instantiate(guestModule, {});
  const ex = inst.exports;
  new Uint8Array(ex.memory.buffer).set(wadBytes, WAD_ADDR);
  ex.init(WAD_ADDR, wadBytes.length);
  const err = ex.last_error();
  if (err !== 0) throw new Error('guest init error code ' + err);
  return { ex, jitMs };
}

// Mobile / iOS Safari fast-boot: prefer the precompiled guest wasm
// (gzip) when available; any failure falls back to live JIT below.
function wantsPrecompiled() {
  try {
    if (new URLSearchParams(location.search).get('precompiled') === '1') return true;
  } catch (_) { /* location unavailable in odd embeddings */ }
  const ua = (typeof navigator !== 'undefined' && navigator.userAgent) || '';
  if (/iPhone|iPad|iPod/i.test(ua)) return true;
  if (/Macintosh/.test(ua) && (navigator.maxTouchPoints || 0) > 1) return true;
  if (/Safari/.test(ua) && !/Chrome|Chromium|CriOS|FxiOS|Edg\//.test(ua)) return true;
  return false;
}
async function tryPrecompiledGuest() {
  if (typeof DecompressionStream === 'undefined') throw new Error('DecompressionStream unavailable');
  const url = new URL('doom_guest.uplcrane.wasm.gz', import.meta.url);
  const r = await fetch(url);
  if (!r.ok) throw new Error('doom_guest.uplcrane.wasm.gz -> HTTP ' + r.status);
  const gz = new Uint8Array(await r.arrayBuffer());
  const t0 = performance.now();
  const stream = new Blob([gz]).stream().pipeThrough(new DecompressionStream('gzip'));
  let wasmBytes = new Uint8Array(await new Response(stream).arrayBuffer());
  guestModule = await WebAssembly.compile(wasmBytes);
  wasmBytes = null; // drop raw bytes right after compile (peak RAM)
  guestBytes = null;
  return performance.now() - t0;
}

// ---------------- WebGL rendering ----------------

const canvas = $('gl');
const gl = canvas.getContext('webgl', { antialias: false, depth: false, stencil: false });
if (!gl) throw new Error('WebGL unavailable');

const VERT = `
attribute vec2 p;
varying vec2 uv;
void main() { uv = vec2(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5); gl_Position = vec4(p, 0.0, 1.0); }`;
const FRAG = `
precision mediump float;
varying vec2 uv;
uniform sampler2D tex;
uniform float scanlines;
void main() {
  vec3 c = texture2D(tex, uv).rgb;
  if (scanlines > 0.5) {
    float s = 0.82 + 0.18 * sin(gl_FragCoord.y * 3.14159265);
    c *= s;
  }
  gl_FragColor = vec4(c, 1.0);
}`;

function makeShader(type, src) {
  const sh = gl.createShader(type);
  gl.shaderSource(sh, src);
  gl.compileShader(sh);
  if (!gl.getShaderParameter(sh, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(sh));
  return sh;
}
const program = gl.createProgram();
gl.attachShader(program, makeShader(gl.VERTEX_SHADER, VERT));
gl.attachShader(program, makeShader(gl.FRAGMENT_SHADER, FRAG));
gl.linkProgram(program);
gl.useProgram(program);

const quad = gl.createBuffer();
gl.bindBuffer(gl.ARRAY_BUFFER, quad);
gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);
const pLoc = gl.getAttribLocation(program, 'p');
gl.enableVertexAttribArray(pLoc);
gl.vertexAttribPointer(pLoc, 2, gl.FLOAT, false, 0, 0);
const scanLoc = gl.getUniformLocation(program, 'scanlines');

const tex = gl.createTexture();
gl.bindTexture(gl.TEXTURE_2D, tex);
gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, FB_W, FB_H, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);

function resize() {
  const dpr = Math.min(window.devicePixelRatio || 1, 2);
  const cw = canvas.clientWidth || innerWidth, ch = canvas.clientHeight || innerHeight;
  const w = Math.round(cw * dpr), h = Math.round(ch * dpr);
  if (canvas.width !== w || canvas.height !== h) { canvas.width = w; canvas.height = h; }
  // 320x200 aspect-preserved letterbox (integer-friendly, crisp).
  const scale = Math.min(w / FB_W, h / FB_H);
  const vw = Math.max(1, Math.floor(FB_W * scale)), vh = Math.max(1, Math.floor(FB_H * scale));
  gl.viewport(Math.floor((w - vw) / 2), Math.floor((h - vh) / 2), vw, vh);
}
addEventListener('resize', resize);
resize();

let scanOn = false;
function renderFrame(ex) {
  const [fbPtr] = ex.fb_info();
  const fb = new Uint8Array(ex.memory.buffer, fbPtr, FB_W * FB_H * 4);
  gl.bindTexture(gl.TEXTURE_2D, tex);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, FB_W, FB_H, 0, gl.RGBA, gl.UNSIGNED_BYTE, fb);
  gl.clearColor(0, 0, 0, 1);
  gl.clear(gl.COLOR_BUFFER_BIT);
  gl.uniform1f(scanLoc, scanOn ? 1 : 0);
  gl.drawArrays(gl.TRIANGLES, 0, 3);
  return fbPtr;
}

// ---------------- Input ----------------
// Guest key codes (verified against PureDOOM defaults):
// LEFT 172, UP 173, RIGHT 174, DOWN 175, strafe-left ',' 44,
// strafe-right '.' 46, CTRL 157 fire, SPACE 32 use, SHIFT 182 run,
// ESC 27, ENTER 13, TAB 9 automap, digits '1'-'7' = 49-55 weapons.

let guest = null; // exports of the live guest instance

// Source-tracked key state: code -> Set<sourceId>. A guest key is held
// down while >=1 source holds it, so keyboard + joystick + diamond +
// canvas-swipe inputs never prematurely cancel each other's keys.
const keySources = new Map();
const activeCodes = new Set(); // codes with >=1 source (mirrors keySources)
function pressKey(src, code) {
  let s = keySources.get(code);
  if (!s) { s = new Set(); keySources.set(code, s); }
  if (s.has(src)) return;
  const wasDown = s.size > 0;
  s.add(src);
  activeCodes.add(code);
  if (NET.active && code >= 49 && code <= 55) NET.pendingWeapon = code - 49;
  if (!wasDown && guest && (!NET.active || code === 9)) guest.key_down(code);
}
function releaseKey(src, code) {
  const s = keySources.get(code);
  if (!s || !s.delete(src)) return;
  if (s.size === 0) {
    keySources.delete(code);
    activeCodes.delete(code);
    if (guest && (!NET.active || code === 9)) guest.key_up(code);
  }
}
function releaseAllSourceKeys(src) {
  for (const [code, s] of [...keySources]) if (s.has(src)) releaseKey(src, code);
}
function syncHeldKeys() { // replay held codes onto a freshly booted guest
  if (!guest) return;
  for (const code of activeCodes) guest.key_down(code);
}
// Legacy single-source sender kept for keyboard/mouse call sites.
function sendKey(code, down) {
  if (down) pressKey('legacy', code); else releaseKey('legacy', code);
}
function isFormTarget(e) {
  const t = e.target;
  return !!t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT' || t.isContentEditable);
}

// ---------------- 2P lockstep Co-op / Deathmatch ----------------
// Verified against PureDOOM.h G_BuildTiccmd: forwardmove[2]={25,50},
// sidemove[2]={24,40}, angleturn[3]={640,1280,320}; key_left adds
// angleturn, key_right subtracts (POSITIVE angleturn = turn LEFT, mouse
// mousex subtracts), strafe-right adds sidemove; BT_ATTACK=1, BT_USE=2,
// BT_CHANGE=4 with weapon index i (digit '1'+i) at <<BT_WEAPONSHIFT(3).
const INPUT_DELAY = 3;
const NET = {
  active: false, starting: false, restoring: false,
  pending: null,        // agreed cfg waiting for cached module/WAD
  agreedMode: null,     // net_mode dictated by P0 via match_ready
  waitTimer: 0,
  slot: 0, mode: 'solo', cfg: 0,
  netTic: 1, netSendTic: INPUT_DELAY + 1,
  localCmds: new Map(), remoteCmds: new Map(),
  hp: [100, 100], frags: [0, 0],
  pendingWeapon: -1,
  session: 0, stallStart: 0, lastResend: 0, lastRemoteTs: 0,
  view: { active: false, mode: 'solo', slot: 0, netTic: 0, executed: 0, p0Hp: 100, p1Hp: 100, p0Frags: 0, p1Frags: 0, stalled: false },
};
window.__net = NET.view;
function netView() {
  const v = NET.view;
  v.active = NET.active; v.mode = NET.mode; v.slot = NET.slot;
  v.netTic = NET.netTic - 1; v.executed = NET.netTic - 1;
  v.p0Hp = NET.hp[0]; v.p1Hp = NET.hp[1];
  v.p0Frags = NET.frags[0]; v.p1Frags = NET.frags[1];
  v.stalled = !!NET.stallStart;
  v.localBuffered = NET.localCmds.size; v.remoteBuffered = NET.remoteCmds.size;
}
function packNetCmd(fwd, side, turnHi, btns) {
  return ((fwd & 0xFF) | ((side & 0xFF) << 8) | ((turnHi & 0xFF) << 16) | ((btns & 0xFF) << 24)) | 0;
}
function clampInt8(v) { return Math.max(-50, Math.min(50, Math.round(v))); }
function captureLocalCmd() {
  const has = (...cs) => cs.some((c) => activeCodes.has(c));
  const run = has(182);
  let fwd = 0;
  if (has(173, 105)) fwd += run ? 50 : 25;
  if (has(175, 116)) fwd -= run ? 50 : 25;
  let side = 0;
  if (has(44)) side -= run ? 40 : 24;
  if (has(46)) side += run ? 40 : 24;
  // Turn: LEFT is positive angleturn in PureDOOM. Arrow/A-left, stick-left
  // and swipe-left all funnel through codes 172 (KeyA maps there too).
  let turnHi = 0;
  const mag = run ? 5 : 2; // 1280>>8 fast, 640>>8 normal
  const vt = (typeof virtTurnNow === 'function') ? virtTurnNow() : { left: false, right: false };
  const left = has(172) || vt.left;
  const right = has(174) || vt.right;
  if (left && !right) turnHi = mag;
  else if (right && !left) turnHi = -mag;
  let btns = 0;
  if (has(157)) btns |= 1; // BT_ATTACK
  if (has(32)) btns |= 2;  // BT_USE
  let wpn = NET.pendingWeapon;
  NET.pendingWeapon = -1;
  if (wpn < 0) for (let w = 49; w <= 55; w++) if (activeCodes.has(w)) { wpn = w - 49; break; }
  if (wpn >= 0 && wpn <= 6) btns |= 4 | ((wpn & 7) << 3); // BT_CHANGE | i<<BT_WEAPONSHIFT
  return packNetCmd(clampInt8(fwd), clampInt8(side), turnHi, btns);
}
function sendNetPkt(seq, cmd) {
  if (!H.ws || H.ws.readyState !== 1) return;
  try { H.ws.send(JSON.stringify({ type: 'net_pkt', seq, data: String(cmd | 0) })); } catch (_) { /* quiet */ }
}
function renderNetPill() {
  const pill = $('netPill'), txt = $('netPillText'), sync = $('netSync');
  if (!pill || !txt) return;
  pill.classList.toggle('on', NET.active || !!NET.pending);
  if (!NET.active && !NET.pending) { if (sync) sync.textContent = ''; return; }
  const badge = (NET.mode === 'coop' || (NET.pending && !NET.pending.deathmatch)) ? 'CO-OP' : 'DM';
  const s = 'P1 ' + NET.hp[0] + '♥ ' + NET.frags[0] + 'F | ' + badge + ' | P2 ' + NET.hp[1] + '♥ ' + NET.frags[1] + 'F';
  if (txt.textContent !== s) txt.textContent = s;
  if (sync) {
    const stalled = NET.stallStart && (performance.now() - NET.stallStart > 500);
    const t = stalled ? ' · Syncing P2…' : '';
    if (sync.textContent !== t) sync.textContent = t;
  }
  netView();
}
function packedNetCfg(cfg) {
  return ((cfg.slot & 3) | ((cfg.deathmatch ? 1 : 0) << 2) | ((cfg.skill & 7) << 3) |
    ((cfg.episode & 15) << 6) | ((cfg.map & 15) << 10)) | 0;
}
function netGuestReady() {
  return !!guestModule && !!wadBytes && !!guest && typeof guest.init_net === 'function' && typeof guest.net_tick === 'function';
}
function netCfgFor(mode) {
  return {
    slot: (H.player === 0 || H.player === 1) ? H.player : 0,
    deathmatch: mode !== 'coop',
    skill: 2, episode: 1, map: 1,
  };
}
async function startNet(cfg) {
  if (NET.active || NET.starting || NET.restoring) return false;
  if (!netGuestReady()) { NET.pending = cfg; renderNetPill(); return false; }
  if (NET.waitTimer) { clearTimeout(NET.waitTimer); NET.waitTimer = 0; }
  NET.starting = true;
  const session = ++NET.session;
  try {
    const inst = await WebAssembly.instantiate(guestModule, {});
    if (session !== NET.session) return false;
    const ex = inst.exports;
    if (typeof ex.init_net !== 'function' || typeof ex.net_tick !== 'function') {
      NET.pending = null; return false;
    }
    new Uint8Array(ex.memory.buffer).set(wadBytes, WAD_ADDR);
    const packedCfg = packedNetCfg(cfg);
    const ret = ex.init_net(WAD_ADDR, wadBytes.length, packedCfg);
    if (ret !== 0) return false;
    if (typeof ex.last_error === 'function' && ex.last_error() !== 0) return false;
    guest = ex;
    NET.pending = null;
    NET.slot = cfg.slot; NET.cfg = packedCfg;
    NET.mode = cfg.deathmatch ? 'deathmatch' : 'coop';
    NET.netTic = 1; NET.netSendTic = INPUT_DELAY + 1;
    NET.localCmds = new Map();
    // NET.remoteCmds may already hold early peer packets: keep them.
    NET.hp = [100, 100]; NET.frags = [0, 0];
    NET.pendingWeapon = -1;
    NET.stallStart = 0; NET.lastResend = 0; NET.lastRemoteTs = performance.now();
    NET.active = true;
    for (let t = 1; t <= INPUT_DELAY; t++) {
      NET.localCmds.set(t, 0);
      sendNetPkt(t, 0);
    }
    if (hudEl) hudEl.classList.remove('open');
    renderNetPill(); netView();
    if (typeof setHydraStatus === 'function') setHydraStatus('2P ' + (NET.mode === 'coop' ? 'Co-op' : 'Deathmatch') + ' · P' + (NET.slot + 1) + ' E1M1');
    return true;
  } catch (_) {
    return false;
  } finally {
    NET.starting = false;
  }
}
async function exitNet() {
  if (!NET.active && !NET.pending && !NET.starting) { renderNetPill(); return false; }
  NET.session++;
  if (NET.waitTimer) { clearTimeout(NET.waitTimer); NET.waitTimer = 0; }
  const wasActive = NET.active;
  NET.active = false; NET.pending = null; NET.agreedMode = null;
  NET.mode = 'solo'; NET.stallStart = 0; NET.pendingWeapon = -1;
  NET.localCmds = new Map(); NET.remoteCmds = new Map();
  NET.netTic = 1; NET.netSendTic = INPUT_DELAY + 1;
  renderNetPill(); netView();
  if (!wasActive || NET.restoring) return false;
  if (!guestModule || !wadBytes) return false;
  NET.restoring = true;
  try {
    const { ex } = await makeGuest();
    guest = ex;
    mapOn = false;
    const mb = $('btnMap'); if (mb) mb.classList.remove('on');
    for (const code of activeCodes) if (code !== 9 && guest.key_down) guest.key_down(code);
    tic = 0; acc = 0;
    netView();
    return true;
  } catch (_) {
    return false;
  } finally {
    NET.restoring = false;
  }
}
function netOnMatched() {
  const slot = (H.player === 0 || H.player === 1) ? H.player : 0;
  NET.slot = slot;
  // Fresh buffers per match; early peer packets refill remoteCmds.
  if (!NET.active && !NET.pending) {
    NET.localCmds = new Map(); NET.remoteCmds = new Map();
    NET.netTic = 1; NET.netSendTic = INPUT_DELAY + 1;
    NET.hp = [100, 100]; NET.frags = [0, 0];
  }
  if (slot === 0) {
    NET.agreedMode = (H.netMode === 'coop' || H.netMode === 'deathmatch') ? H.netMode : 'deathmatch';
    try { if (H.ws && H.ws.readyState === 1) H.ws.send(JSON.stringify({ type: 'match_ready', net_mode: NET.agreedMode, skill: 2, map: 1 })); } catch (_) { /* quiet */ }
    startNet(netCfgFor(NET.agreedMode)).catch(() => { /* quiet */ });
  } else if (NET.agreedMode) {
    startNet(netCfgFor(NET.agreedMode)).catch(() => { /* quiet */ });
  } else if (!NET.waitTimer && !NET.pending) {
    // P1 waits for P0's match_ready (relay matched echoes own net_mode);
    // fall back to own mode after 400 ms so a lost ready never stalls.
    NET.waitTimer = setTimeout(() => {
      NET.waitTimer = 0;
      if (!NET.active && !H.solo && H.matched) {
        startNet(netCfgFor(NET.agreedMode || H.netMode)).catch(() => { /* quiet */ });
      }
    }, 400);
    renderNetPill();
  }
  netView();
}
function netStep() {
  if (!NET.active || !guest) return;
  // Capture ahead up to INPUT_DELAY+2 buffered local tics.
  if (NET.netSendTic - NET.netTic <= INPUT_DELAY + 2) {
    const cmd = captureLocalCmd();
    NET.localCmds.set(NET.netSendTic, cmd);
    sendNetPkt(NET.netSendTic, cmd);
    NET.netSendTic++;
  }
  let steps = 0;
  while (NET.localCmds.has(NET.netTic) && NET.remoteCmds.has(NET.netTic) && steps < 2) {
    const local = NET.localCmds.get(NET.netTic);
    const remote = NET.remoteCmds.get(NET.netTic);
    const p0Cmd = NET.slot === 0 ? local : remote;
    const p1Cmd = NET.slot === 0 ? remote : local;
    const packed = guest.net_tick(NET.netTic, p0Cmd | 0, p1Cmd | 0) | 0;
    const u = packed >>> 0;
    NET.hp = [u & 0xFF, (u >>> 8) & 0xFF];
    NET.frags = [(u >>> 16) & 0xFF, (u >>> 24) & 0xFF];
    NET.localCmds.delete(NET.netTic);
    NET.remoteCmds.delete(NET.netTic);
    const done = NET.netTic;
    NET.netTic++;
    tic = done;
    pumpAudio();
    hydraSendTic(done, true);
    steps++;
  }
  // Stall handling: resend buffered local cmds, show Syncing after 500 ms.
  if (NET.localCmds.has(NET.netTic) && !NET.remoteCmds.has(NET.netTic)) {
    const now = performance.now();
    if (!NET.stallStart) NET.stallStart = now;
    if (now - NET.stallStart > 180 && now - NET.lastResend >= 250) {
      NET.lastResend = now;
      for (const [seq, cmd] of NET.localCmds) sendNetPkt(seq, cmd);
    }
  } else {
    NET.stallStart = 0;
  }
  renderNetPill();
}

const KEYMAP = {
  ArrowUp: [173, 105], KeyW: [173, 105],
  ArrowDown: [175, 116], KeyS: [175, 116],
  ArrowLeft: [172], KeyA: [172],
  ArrowRight: [174], KeyD: [174],
  ControlLeft: [157], ControlRight: [157], KeyF: [157],
  KeyE: [32], Space: [32],
  ShiftLeft: [182], ShiftRight: [182],
  Escape: [27], Enter: [13], NumpadEnter: [13],
  Tab: [9], KeyM: [9],
  Digit1: [49], Digit2: [50], Digit3: [51], Digit4: [52],
  Digit5: [53], Digit6: [54], Digit7: [55],
};
const held = new Set();
addEventListener('keydown', (e) => {
  if (isFormTarget(e)) return;
  const codes = KEYMAP[e.code];
  if (!codes) return;
  e.preventDefault();
  if (e.repeat || held.has(e.code)) return;
  held.add(e.code);
  for (const c of codes) pressKey('kbd:' + e.code, c);
});
addEventListener('keyup', (e) => {
  if (isFormTarget(e)) return;
  const codes = KEYMAP[e.code];
  if (!codes) return;
  held.delete(e.code);
  for (const c of codes) releaseKey('kbd:' + e.code, c);
});
addEventListener('blur', () => {
  for (const code of held) for (const c of KEYMAP[code] || []) releaseKey('kbd:' + code, c);
  held.clear();
  releaseAllVirtualKeys();
});

// Mouse: hold to fire. Touch on the canvas: swipe-to-turn (see below).
let mouseFire = false;
canvas.addEventListener('pointerdown', (e) => {
  if (e.pointerType === 'mouse' && e.button === 0) { mouseFire = true; pressKey('mouse', 157); }
});
addEventListener('pointerup', (e) => {
  if (mouseFire && e.pointerType === 'mouse') { mouseFire = false; releaseKey('mouse', 157); }
});

// ---------------- Haptics + WebAudio SFX ----------------
// PCM format verified in PureDOOM.h: SAMPLECOUNT=512 stereo frames,
// SAMPLERATE=11025, BUFMUL=4 -> 1024 interleaved Int16 (L,R,...) = 2048
// bytes per buffer (~46.4 ms). doom_get_sound_buffer() mixes one buffer
// via I_UpdateSound() and returns mixbuffer; the guest export wraps it
// as sound_ptr().
const SFX_FRAMES = 512;
const SFX_RATE = 11025;
const SFX_SAMPLES = SFX_FRAMES * 2; // interleaved Int16 count
const HAPTIC_PROFILES = {
  tap: { vibrate: 10, strong: 0.15, weak: 0.30, duration: 30 },
  rim: { vibrate: 8, strong: 0.10, weak: 0.20, duration: 25 },
  fire: { vibrate: 24, strong: 0.50, weak: 0.30, duration: 50 },
  boom: { vibrate: 32, strong: 0.90, weak: 0.50, duration: 80 },
};
const isIOSDevice = (() => {
  const ua = (typeof navigator !== 'undefined' && navigator.userAgent) || '';
  if (/iPhone|iPad|iPod/i.test(ua)) return true;
  // iPadOS Safari masquerades as macOS; desktop Chrome on a touchscreen
  // Mac must not be mistaken for it, or it would lose navigator.vibrate.
  return /Macintosh/.test(ua) && /Safari/.test(ua) && !/Chrome|Chromium|Edg\//.test(ua)
    && (navigator.maxTouchPoints || 0) > 1;
})();
const hapticLabel = $('haptic-label');
let hapticsEnabled = false;
try {
  const saved = localStorage.getItem('doom-haptics');
  hapticsEnabled = saved !== null
    ? saved === '1'
    : (matchMedia('(pointer: coarse)').matches || 'ontouchstart' in window);
} catch (_) { /* storage unavailable: coarse-pointer default stands */ }
const hapticState = { counts: { tap: 0, rim: 0, fire: 0, boom: 0 }, lastKind: '', lastAt: 0, iosClicks: 0 };
let lastIosHapticMs = 0;
let lastBoomMs = 0;

function triggerHaptic(kind, opts) {
  if (!hapticsEnabled) return false;
  const prof = HAPTIC_PROFILES[kind];
  if (!prof) return false;
  const now = Date.now();
  const fromGesture = !opts || opts.fromGesture !== false;
  let fired = false;
  if (isIOSDevice && hapticLabel && fromGesture) {
    if (now - lastIosHapticMs >= 35) {
      lastIosHapticMs = now;
      try {
        hapticLabel.click();
        hapticState.iosClicks++;
        fired = true;
        const sw = $('haptic-switch');
        if (sw && document.activeElement === sw) sw.blur();
      } catch (_) { /* quiet */ }
    }
  } else if (!isIOSDevice) {
    try {
      // Chrome logs (and drops) vibrate calls before any tap; real button
      // presses always carry activation, so skip quietly until then.
      const ua = navigator.userActivation;
      const activated = !ua || ua.hasBeenActive || ua.isActive;
      if (activated && typeof navigator.vibrate === 'function') { navigator.vibrate(prof.vibrate); fired = true; }
    } catch (_) { /* quiet */ }
  }
  try {
    const pads = typeof navigator.getGamepads === 'function' ? navigator.getGamepads() : null;
    if (pads) {
      for (const gp of pads) {
        const act = gp && gp.vibrationActuator;
        if (act && typeof act.playEffect === 'function') {
          const p = act.playEffect('dual-rumble', {
            strongMagnitude: prof.strong, weakMagnitude: prof.weak, duration: prof.duration,
          });
          if (p && typeof p.catch === 'function') p.catch(() => { /* quiet */ });
          fired = true;
        }
      }
    }
  } catch (_) { /* quiet */ }
  if (fired) {
    hapticState.counts[kind]++;
    hapticState.lastKind = kind;
    hapticState.lastAt = now;
  }
  return fired;
}
// Subtle repeat pulse while a joypad FIRE source holds the fire key.
let firePulseTimer = 0;
function padFireHeld() {
  const srcs = keySources.get(157);
  if (!srcs) return false;
  for (const s of srcs) if (s.startsWith('diamond:') || s.startsWith('btn:btnFire')) return true;
  return false;
}
function startFirePulse() {
  if (firePulseTimer) return;
  firePulseTimer = setInterval(() => {
    if (!padFireHeld()) { clearInterval(firePulseTimer); firePulseTimer = 0; return; }
    triggerHaptic('fire', { fromGesture: true });
  }, 180);
}
function maybeBoomHaptic(peakAbs) {
  if (!(peakAbs > 0.55)) return;
  const now = Date.now();
  if (now - lastBoomMs < 140) return;
  lastBoomMs = now;
  triggerHaptic('boom', { fromGesture: false });
}

// SFX engine: OFF by default. The AudioContext is only created/resumed
// inside the SFX toggle's click gesture (iOS Safari unlock requirement).
let sfxEnabled = false;
let audioCtx = null;
let masterGain = null;
let nextAudioTime = 0;
let sfxScheduled = 0;
let sfxPeak = 0;
const sfxBtn = $('sfxToggle');

function sfxAvailable() {
  return !!guest && typeof guest.sound_ptr === 'function';
}
function renderSfxBtn() {
  if (!sfxBtn) return;
  sfxBtn.setAttribute('aria-pressed', String(sfxEnabled));
  sfxBtn.textContent = sfxEnabled ? 'SFX ON' : 'SFX OFF';
  sfxBtn.classList.toggle('on', sfxEnabled);
}
function pumpAudio() {
  if (!sfxEnabled || !audioCtx || audioCtx.state !== 'running') return;
  if (!sfxAvailable()) return;
  try {
    let lead = nextAudioTime - audioCtx.currentTime;
    if (lead < 0) {
      nextAudioTime = audioCtx.currentTime + 0.03;
      lead = nextAudioTime - audioCtx.currentTime;
    }
    let made = 0;
    while (nextAudioTime - audioCtx.currentTime < 0.11 && made < 2) {
      let ptr = 0;
      try { ptr = guest.sound_ptr() >>> 0; } catch (_) { break; }
      if (!ptr) break;
      const pcm = new Int16Array(guest.memory.buffer, ptr, SFX_SAMPLES);
      const buf = audioCtx.createBuffer(2, SFX_FRAMES, SFX_RATE);
      const chL = buf.getChannelData(0);
      const chR = buf.getChannelData(1);
      let peak = 0;
      for (let i = 0; i < SFX_FRAMES; i++) {
        const l = pcm[2 * i];
        const r = pcm[2 * i + 1];
        chL[i] = l / 32768;
        chR[i] = r / 32768;
        const al = l < 0 ? -l : l;
        const ar = r < 0 ? -r : r;
        if (al > peak) peak = al;
        if (ar > peak) peak = ar;
      }
      sfxPeak = peak / 32768;
      const src = audioCtx.createBufferSource();
      src.buffer = buf;
      src.connect(masterGain);
      src.start(nextAudioTime);
      nextAudioTime += buf.duration;
      sfxScheduled++;
      made++;
      maybeBoomHaptic(sfxPeak);
    }
  } catch (_) { /* audio must never break the game loop */ }
}
function setSfxEnabled(on) {
  // Synchronous create/resume here keeps this inside the tap gesture.
  if (on) {
    const AC = window.AudioContext || window.webkitAudioContext;
    if (!AC) { sfxEnabled = false; renderSfxBtn(); return; }
    try {
      if (!audioCtx) {
        audioCtx = new AC();
        masterGain = audioCtx.createGain();
        masterGain.gain.value = 0.85;
        masterGain.connect(audioCtx.destination);
      }
      if (masterGain) masterGain.gain.setTargetAtTime(0.85, audioCtx.currentTime, 0.02);
      sfxEnabled = true;
      nextAudioTime = audioCtx.currentTime + 0.04;
      const p = audioCtx.resume();
      if (p && typeof p.catch === 'function') p.catch(() => { /* stays pending until next gesture */ });
    } catch (_) {
      sfxEnabled = false;
    }
  } else {
    sfxEnabled = false;
    try {
      if (audioCtx && masterGain) {
        masterGain.gain.setTargetAtTime(0, audioCtx.currentTime, 0.02);
        const p = audioCtx.suspend();
        if (p && typeof p.catch === 'function') p.catch(() => { /* quiet */ });
      }
    } catch (_) { /* quiet */ }
  }
  renderSfxBtn();
}
if (sfxBtn) sfxBtn.addEventListener('click', () => setSfxEnabled(!sfxEnabled));
document.addEventListener('visibilitychange', () => {
  try {
    if (!audioCtx) return;
    if (document.hidden) {
      if (masterGain) masterGain.gain.setValueAtTime(0, audioCtx.currentTime);
      const p = audioCtx.suspend();
      if (p && typeof p.catch === 'function') p.catch(() => { /* quiet */ });
    } else if (sfxEnabled) {
      if (masterGain) masterGain.gain.setTargetAtTime(0.85, audioCtx.currentTime, 0.02);
      nextAudioTime = audioCtx.currentTime + 0.04;
      const p = audioCtx.resume();
      if (p && typeof p.catch === 'function') p.catch(() => { /* quiet */ });
    }
  } catch (_) { /* quiet */ }
});
window.__sfx = {
  enabled: () => sfxEnabled,
  available: () => sfxAvailable(),
  ctxState: () => (audioCtx ? audioCtx.state : null),
  scheduled: () => sfxScheduled,
  peak: () => sfxPeak,
  pump: () => pumpAudio(),
};

// HPT toggle button.
const hptBtn = $('hptToggle');
function renderHptBtn() {
  if (!hptBtn) return;
  hptBtn.setAttribute('aria-pressed', String(hapticsEnabled));
  hptBtn.textContent = hapticsEnabled ? 'HPT ON' : 'HPT OFF';
  hptBtn.classList.toggle('on', hapticsEnabled);
}
if (hptBtn) {
  hptBtn.addEventListener('click', () => {
    hapticsEnabled = !hapticsEnabled;
    try { localStorage.setItem('doom-haptics', hapticsEnabled ? '1' : '0'); } catch (_) { /* quiet */ }
    renderHptBtn();
    if (hapticsEnabled) triggerHaptic('tap', { fromGesture: true });
  });
}
renderSfxBtn();
renderHptBtn();
window.__haptic = {
  enabled: () => hapticsEnabled,
  trigger: (kind) => triggerHaptic(kind, { fromGesture: true }),
  counts: () => ({ ...hapticState.counts }),
  lastKind: () => hapticState.lastKind,
  iosClicks: () => hapticState.iosClicks,
  isIOS: () => isIOSDevice,
};

// ---------------- Touch joypad ----------------
const touchEl = $('touch');
const padToggleEl = $('padToggle');
const stickTurn = { left: false, right: false };
const swipeTurn = { left: false, right: false };
const virtTurnNow = () => ({ left: stickTurn.left || swipeTurn.left, right: stickTurn.right || swipeTurn.right });
let wpnSlot = 1;
let mapOn = false;

function releaseAllVirtualKeys() {
  const srcs = new Set();
  for (const s of keySources.values()) for (const src of s) {
    if (!src.startsWith('kbd:') && src !== 'mouse') srcs.add(src);
  }
  for (const src of srcs) releaseAllSourceKeys(src);
  diamondState.clear();
  resetStick();
  stopCanvasTurn();
  document.querySelectorAll('#touch .active').forEach((el) => el.classList.remove('active'));
}
addEventListener('pointercancel', () => releaseAllVirtualKeys());
addEventListener('touchcancel', () => releaseAllVirtualKeys(), { passive: true });
document.addEventListener('visibilitychange', () => { if (document.hidden) releaseAllVirtualKeys(); });
addEventListener('pagehide', () => releaseAllVirtualKeys());

function setPadVisible(on) {
  touchEl.classList.toggle('on', on);
  document.body.classList.toggle('pad-on', on);
  if (padToggleEl) padToggleEl.classList.toggle('on', on);
  if (!on) releaseAllVirtualKeys();
  resize();
}
if (padToggleEl) padToggleEl.addEventListener('click', () => setPadVisible(!touchEl.classList.contains('on')));

function bindPadButton(btn, code, onTap) {
  const activePointers = new Set();
  const src = (id) => 'btn:' + (btn.id || code) + ':' + id;
  btn.addEventListener('pointerdown', (e) => {
    e.preventDefault();
    activePointers.add(e.pointerId);
    btn.classList.add('active');
    pressKey(src(e.pointerId), code);
    if (btn.id === 'btnFire') {
      triggerHaptic('fire', { fromGesture: true });
      startFirePulse();
    } else {
      triggerHaptic('tap', { fromGesture: true });
    }
    if (onTap) onTap();
  });
  const up = (e) => {
    if (!activePointers.delete(e.pointerId)) return;
    releaseKey(src(e.pointerId), code);
    if (activePointers.size === 0) btn.classList.remove('active');
  };
  btn.addEventListener('pointerup', up);
  btn.addEventListener('pointercancel', up);
  btn.addEventListener('lostpointercapture', up);
  btn.addEventListener('contextmenu', (e) => e.preventDefault());
}
for (const btn of document.querySelectorAll('#touch [data-code]')) {
  if (btn.classList.contains('dbtn')) continue; // diamond handled below (thumb-roll)
  const code = Number(btn.dataset.code);
  bindPadButton(btn, code, btn.id === 'btnMap' ? () => {
    mapOn = !mapOn;
    btn.classList.toggle('on', mapOn);
  } : null);
}

// Diamond: per-pointer tracking with hit-testing on move, so a thumb
// rolling RUN -> FIRE (or a second finger landing) swaps cleanly.
const diamondEl = $('diamond');
const diamondBtns = [...diamondEl.querySelectorAll('.dbtn')];
const diamondState = new Map(); // pointerId -> {btn, code}
let wpnTimer = 0;
function diamondHit(x, y) {
  const el = document.elementFromPoint(x, y);
  const btn = el && el.closest ? el.closest('.dbtn') : null;
  if (btn && diamondEl.contains(btn)) return btn;
  // Generous fallback: nearest button center within 1.3 radii.
  let best = null, bestD = Infinity;
  for (const b of diamondBtns) {
    const r = b.getBoundingClientRect();
    const d = Math.hypot(x - (r.left + r.width / 2), y - (r.top + r.height / 2));
    if (d < bestD) { bestD = d; best = b; }
  }
  return best && bestD <= diamondBtns[0].getBoundingClientRect().width * 0.85 ? best : null;
}
function diamondPress(pointerId, btn) {
  if (!btn) return;
  if (btn.id === 'btnFire') {
    triggerHaptic('fire', { fromGesture: true });
    startFirePulse();
  } else {
    triggerHaptic('tap', { fromGesture: true });
  }
  let code = Number(btn.dataset.code);
  if (btn.id === 'btnWpn') {
    wpnSlot = (wpnSlot % 7) + 1;
    $('wpnNum').textContent = String(wpnSlot);
    code = 48 + wpnSlot;
    clearTimeout(wpnTimer);
    pressKey('btn:wpn', code);
    wpnTimer = setTimeout(() => releaseKey('btn:wpn', code), 120);
  } else {
    pressKey('diamond:' + pointerId, code);
  }
  btn.classList.add('active');
  diamondState.set(pointerId, { btn, code });
}
function diamondRelease(pointerId) {
  const cur = diamondState.get(pointerId);
  if (!cur) return;
  diamondState.delete(pointerId);
  if (cur.btn.id !== 'btnWpn') releaseKey('diamond:' + pointerId, cur.code);
  if (![...diamondState.values()].some((v) => v.btn === cur.btn)) cur.btn.classList.remove('active');
}
diamondEl.addEventListener('pointerdown', (e) => {
  e.preventDefault();
  diamondPress(e.pointerId, diamondHit(e.clientX, e.clientY));
});
diamondEl.addEventListener('pointermove', (e) => {
  const cur = diamondState.get(e.pointerId);
  if (!cur) return;
  e.preventDefault();
  const hit = diamondHit(e.clientX, e.clientY);
  if (hit === cur.btn) return;
  diamondRelease(e.pointerId);
  if (hit) diamondPress(e.pointerId, hit);
});
diamondEl.addEventListener('pointerup', (e) => diamondRelease(e.pointerId));
diamondEl.addEventListener('pointercancel', (e) => diamondRelease(e.pointerId));
diamondEl.addEventListener('lostpointercapture', (e) => diamondRelease(e.pointerId));
diamondEl.addEventListener('contextmenu', (e) => e.preventDefault());

// Left analog stick: floating grab anywhere in the zone, tracking by
// pointerId even outside the ring (knob clamped to rim travel).
const stickZone = $('stickZone');
const stickBase = $('stickBase');
const stickKnob = $('stickKnob');
const STICK_SRC = 'stick';
let stickPointer = null;
let stickWasRim = false;
function stickUpdate(clientX, clientY) {
  const r = stickBase.getBoundingClientRect();
  const cx = r.left + r.width / 2, cy = r.top + r.height / 2;
  const travel = Math.max(10, r.width / 2 - 14);
  let dx = clientX - cx, dy = clientY - cy;
  const len = Math.hypot(dx, dy);
  const cl = Math.min(len, travel);
  const ux = len > 0 ? dx / len : 0, uy = len > 0 ? dy / len : 0;
  const kx = ux * cl, ky = uy * cl;
  stickKnob.style.transform = 'translate(calc(-50% + ' + kx.toFixed(1) + 'px), calc(-50% + ' + ky.toFixed(1) + 'px))';
  const atRim = len / travel > 0.85;
  if (atRim && !stickWasRim) triggerHaptic('rim', { fromGesture: true });
  stickWasRim = atRim;
  stickBase.classList.toggle('rim', atRim);
  const DEAD = 0.18;
  const nx = dx / travel, ny = dy / travel;
  const set = (code, on) => { if (on) pressKey(STICK_SRC, code); else releaseKey(STICK_SRC, code); };
  set(173, ny < -DEAD);
  set(175, ny > DEAD);
  set(172, nx < -DEAD);
  set(174, nx > DEAD);
  stickTurn.left = nx < -DEAD;
  stickTurn.right = nx > DEAD;
}
function resetStick() {
  stickPointer = null;
  stickWasRim = false;
  releaseAllSourceKeys(STICK_SRC);
  stickTurn.left = false;
  stickTurn.right = false;
  if (stickKnob) stickKnob.style.transform = 'translate(-50%, -50%)';
  if (stickBase) stickBase.classList.remove('rim');
}
stickZone.addEventListener('pointerdown', (e) => {
  if (stickPointer !== null) return;
  e.preventDefault();
  stickPointer = e.pointerId;
  triggerHaptic('tap', { fromGesture: true });
  try { stickZone.setPointerCapture(e.pointerId); } catch (_) { /* track via move on zone anyway */ }
  stickUpdate(e.clientX, e.clientY);
});
stickZone.addEventListener('pointermove', (e) => {
  if (e.pointerId !== stickPointer) return;
  e.preventDefault();
  stickUpdate(e.clientX, e.clientY);
});
const stickEnd = (e) => { if (e.pointerId === stickPointer) resetStick(); };
stickZone.addEventListener('pointerup', stickEnd);
stickZone.addEventListener('pointercancel', stickEnd);
stickZone.addEventListener('lostpointercapture', stickEnd);
stickZone.addEventListener('contextmenu', (e) => e.preventDefault());

// Canvas swipe-to-turn: horizontal drag turns, stillness/lift stops.
const SWIPE_SRC = 'canvasSwipe';
let swipePointer = null, swipeLastX = 0, swipeTimer = 0;
function stopCanvasTurn() {
  clearTimeout(swipeTimer);
  releaseAllSourceKeys(SWIPE_SRC);
  swipeTurn.left = false;
  swipeTurn.right = false;
}
canvas.addEventListener('pointerdown', (e) => {
  if (e.pointerType === 'mouse') return;
  swipePointer = e.pointerId;
  swipeLastX = e.clientX;
});
canvas.addEventListener('pointermove', (e) => {
  if (e.pointerType === 'mouse' || e.pointerId !== swipePointer) return;
  e.preventDefault();
  const dx = e.clientX - swipeLastX;
  swipeLastX = e.clientX;
  if (dx > 2) { pressKey(SWIPE_SRC, 174); releaseKey(SWIPE_SRC, 172); swipeTurn.right = true; swipeTurn.left = false; }
  else if (dx < -2) { pressKey(SWIPE_SRC, 172); releaseKey(SWIPE_SRC, 174); swipeTurn.left = true; swipeTurn.right = false; }
  clearTimeout(swipeTimer);
  swipeTimer = setTimeout(stopCanvasTurn, 140);
});
const swipeEnd = (e) => {
  if (e.pointerId !== swipePointer) return;
  swipePointer = null;
  stopCanvasTurn();
};
canvas.addEventListener('pointerup', swipeEnd);
canvas.addEventListener('pointercancel', swipeEnd);

const coarse = matchMedia('(pointer: coarse)').matches || 'ontouchstart' in window;
if (coarse) setPadVisible(true);

// Test/diagnostic surface (read-only snapshot of live key state).
window.__pad = {
  activeCodes: () => [...activeCodes].sort((a, b) => a - b),
  sourcesFor: (code) => [...(keySources.get(code) || [])],
  wpnSlot: () => wpnSlot,
  virtTurn: () => virtTurnNow(),
  setPadVisible,
  releaseAllVirtualKeys,
};

// Drag-and-drop a .wad to swap games (re-inits a fresh guest).
addEventListener('dragover', (e) => e.preventDefault());
addEventListener('drop', async (e) => {
  e.preventDefault();
  const f = e.dataTransfer.files && e.dataTransfer.files[0];
  if (!f) return;
  try {
    setStatus('loading ' + f.name + '…');
    wadBytes = new Uint8Array(await f.arrayBuffer());
    const { ex } = await makeGuest();
    guest = ex;
    releaseAllVirtualKeys();
    keySources.clear();
    activeCodes.clear();
    syncHeldKeys();
    setStatus('');
  } catch (err) {
    setStatus('error: ' + err.message);
  }
});

// ---------------- HUD ----------------

const hudEl = $('hud');
$('hudToggle').addEventListener('click', () => hudEl.classList.toggle('open'));
$('btnTouch').addEventListener('click', () => setPadVisible(!touchEl.classList.contains('on')));
$('optScan').addEventListener('change', (e) => { scanOn = e.target.checked; });
let uncapped = false;
$('optUncapped').addEventListener('change', (e) => { uncapped = e.target.checked; });

const REF_GAMETIC = 1958;
const REF_FB_SHA256 = 'e1763d711afedc0d47f327a7dd7094eaf210f64d2355d4add5d688477004d82e';

// Chunked DEMO1 parity check on a side instance (non-blocking).
$('btnVerify').addEventListener('click', async () => {
  const out = $('hVerify');
  if (!guestModule || !wadBytes) return;
  out.textContent = 'running…';
  try {
    const inst = await WebAssembly.instantiate(guestModule, {});
    const ex = inst.exports;
    new Uint8Array(ex.memory.buffer).set(wadBytes, WAD_ADDR);
    ex.init(WAD_ADDR, wadBytes.length);
    for (let tic = 1; tic <= 2000; tic++) {
      ex.tick(tic);
      if (tic % 100 === 0) await new Promise((r) => setTimeout(r, 0));
    }
    const [fb, gametic] = ex.fb_info();
    const sha = await sha256hex(new Uint8Array(ex.memory.buffer).slice(fb, fb + FB_W * FB_H * 4));
    const ok = gametic === REF_GAMETIC && sha === REF_FB_SHA256 && ex.last_error() === 0;
    out.textContent = ok ? `DEMO1 PASS gametic=${gametic}` : `FAIL gametic=${gametic} sha=${sha.slice(0, 12)}…`;
  } catch (err) {
    out.textContent = 'error: ' + err.message;
  }
});

// ---------------- Hydra L2 multiplayer + live telemetry ----------------
// Public relay only. Optional ?ws= / ?stats= overrides apply solely on
// localhost for local testing; production always uses the public endpoints.

const isLocalHost = location.hostname === 'localhost' || location.hostname === '127.0.0.1';
const pageParams = new URLSearchParams(location.search);
const sameOriginWs = (location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/api/hydra/play';
const HYDRA_WS_URL = (isLocalHost && pageParams.get('ws')) || sameOriginWs;
const HYDRA_STATS_URL = (isLocalHost && pageParams.get('stats')) || '/api/hydra/stats';

const H = {
  ws: null, intent: false, matched: false, player: null, room: '', roomLink: '',
  solo: false, netMode: 'deathmatch', peerConnected: null,
  txMode: 'per_frame', headOpen: null, stats: null, statsOk: false, statsLast: 0,
  snap: null, snapMs: null, lastTx: null, confirmed: null, peer: null,
  hash: '0'.repeat(64), hashPending: false, lastGametic: 0, lastSendTs: 0,
  retries: 0, reconnectTimer: 0, pingTimer: 0, statsTimer: 0,
  sessionKey: null, sessionPubHex: '', session: null,
  sessionRegistering: false, sessionDeclined: false, sessionClosing: false, swept: false,
};
window.__hydra = H;

const hydraEls = {};
for (const id of ['hydraPill', 'hydraPillState', 'hydraPillTps', 'hydraRoom', 'hydraRoomRow',
  'hHydraRoomLink', 'btnHydraSolo', 'btnHydraJoin', 'btnHydraLeave', 'btnHydraCopy', 'btnHydraShare', 'hHydraStatus',
  'hHydraHead', 'hHydraTps', 'hHydraPeak', 'hHydraConfirmed', 'hHydraSnap', 'hHydraPeer', 'hHydraSession']) {
  hydraEls[id] = $(id);
}

function shortId(v) {
  if (v === null || v === undefined || v === '') return '—';
  const s = String(v);
  return s.length > 12 ? s.slice(0, 10) + '…' : s;
}
function fmtNum(v) {
  if (v === null || v === undefined || v === '') return '—';
  const n = Number(v);
  if (!Number.isFinite(n)) return '—';
  return Number.isInteger(n) ? String(n) : n.toFixed(1);
}
function sanitizeRoom(v) {
  const s = String(v || '').trim();
  return /^[A-Za-z0-9_-]{1,32}$/.test(s) ? s.toLowerCase() : '';
}
function setHydraText(id, txt) {
  const el = hydraEls[id];
  if (el && el.textContent !== txt) el.textContent = txt;
}
function roomInputVal() {
  return hydraEls.hydraRoom ? hydraEls.hydraRoom.value : '';
}

function renderPill() {
  const pill = hydraEls.hydraPill;
  if (!pill) return;
  const fresh = H.stats && (Date.now() - H.statsLast < 6000);
  const connected = !!(H.matched || (H.intent && H.ws));
  pill.classList.toggle('live', !!fresh || connected);
  const label = H.solo && connected ? 'SOLO' : (connected || fresh ? 'LIVE' : 'STANDBY');
  setHydraText('hydraPillState', label);
  const tps = fresh ? fmtNum(H.stats.live_tps_1s) : '—';
  const ms = fresh ? fmtNum(H.snapMs !== null && H.snapMs !== undefined ? H.snapMs : H.stats.median_snapshot_ms) : '—';
  setHydraText('hydraPillTps', '· ' + tps + ' TPS · ' + ms + ' ms');
}
function renderHead() {
  const s = H.stats || {};
  const ids = Array.isArray(s.open_head_ids) ? s.open_head_ids : [];
  let txt = '—';
  if (ids.length) txt = 'Preview ' + shortId(ids[0]);
  else if (H.headOpen === true) txt = 'Preview head open';
  else if (H.headOpen === false) txt = 'Preview head pending';
  if (s.open_heads !== undefined && s.open_heads !== null) txt += ' · open ' + fmtNum(s.open_heads);
  if (H.headOpen !== null) txt += ' · head_open ' + (H.headOpen ? 'true' : 'false');
  setHydraText('hHydraHead', txt);
}
function renderStats() {
  const s = H.stats;
  if (s) {
    setHydraText('hHydraTps', fmtNum(s.live_tps_1s) + ' / ' + fmtNum(s.live_tps_10s));
    setHydraText('hHydraPeak', fmtNum(s.peak_tps));
    const conf = [s.total_confirmed_txs, H.confirmed].filter((v) => Number.isFinite(Number(v)));
    if (conf.length) setHydraText('hHydraConfirmed', fmtNum(Math.max(...conf.map(Number))));
    renderHead();
  }
  renderPill();
}
function renderSnap() {
  let txt = '—';
  if (H.snap !== null && H.snap !== undefined) {
    txt = '#' + H.snap + ' · ' + fmtNum(H.snapMs) + ' ms';
  } else if (H.snapMs !== null) {
    txt = fmtNum(H.snapMs) + ' ms';
  }
  if (H.lastTx) txt += ' · tx ' + shortId(H.lastTx);
  setHydraText('hHydraSnap', txt);
}
function renderPeer() {
  let txt = '—';
  if (H.solo) {
    txt = 'Solo L2 · local tic ' + H.lastGametic + ' · ' + shortId(H.hash);
  } else if (H.peer) {
    txt = 'P' + ((H.peer.player ?? 1) + 1) + ' tic ' + fmtNum(H.peer.gametic) +
      ' · ' + shortId(H.peer.mem_hash) + ' · local tic ' + H.lastGametic + ' · ' + shortId(H.hash);
  } else if (H.lastGametic) {
    txt = 'local tic ' + H.lastGametic + ' · ' + shortId(H.hash);
  }
  setHydraText('hHydraPeer', txt);
}
// ---------------- Browser-signed ephemeral session txs ----------------
// Lazy-loaded so a missing/broken signer can never break boot or the
// tic/checkpoint fallback. Signing runs on a 1-deep queue (latest job
// wins, strictly sequential) off the render path.
let cardanoTxMod = null;
let cardanoTxPromise = null;
function loadCardanoTx() {
  if (cardanoTxMod) return Promise.resolve(cardanoTxMod);
  if (!cardanoTxPromise) {
    cardanoTxPromise = import('./cardano_tx.js')
      .then((m) => { cardanoTxMod = m; return m; })
      .catch((e) => { cardanoTxPromise = null; throw e; });
  }
  return cardanoTxPromise;
}
const signQ = { running: false, queued: null };
function renderSession() {
  let txt = '—';
  const pre = H.solo ? 'Solo L2 · ' : '';
  if (H.session) {
    txt = pre + 'Browser-Signed (Ed25519) · ' + shortId(H.session.addrHex) + ' · ' + shortId(H.session.utxoHash);
  } else if (H.sessionDeclined) {
    txt = 'declined — tic fallback';
  } else if (H.sessionKey) {
    txt = 'registering…';
  }
  setHydraText('hHydraSession', txt);
}
function resetSessionState() {
  H.session = null;
  H.sessionKey = null;
  H.sessionPubHex = '';
  H.sessionRegistering = false;
  H.sessionDeclined = false;
  H.sessionClosing = false;
  H.swept = false;
  signQ.queued = null;
  renderSession();
}
async function ensureSessionRegistered() {
  if (!H.matched || H.headOpen !== true) return;
  if (H.sessionKey || H.sessionRegistering || H.sessionDeclined || H.session) return;
  if (!H.ws || H.ws.readyState !== 1) return;
  H.sessionRegistering = true;
  try {
    const txm = await loadCardanoTx();
    const key = await txm.createEphemeralKey();
    H.sessionKey = key;
    H.sessionPubHex = txm.bytesToHex(key.publicKeyBytes);
    H.sessionRegistering = false;
    if (H.ws && H.ws.readyState === 1 && H.matched) {
      H.ws.send(JSON.stringify({ type: 'register_session', pubkey_hex: H.sessionPubHex }));
    }
    renderSession();
  } catch (_) {
    H.sessionRegistering = false; // tic/checkpoint fallback stays intact
    renderSession();
  }
}
async function signOne(job) {
  if (!H.session || !H.sessionKey || !H.ws || H.ws.readyState !== 1) return;
  try {
    const txm = await loadCardanoTx();
    const s = H.session;
    if (!s || !H.sessionKey) return;
    const meta = { g: job.gametic, h: job.memHash, p: H.player ?? 0, c: job.cmd };
    const built = await txm.buildSignedZeroFeeTx({
      utxoHashHex: s.utxoHash, utxoIx: s.utxoIx, lovelace: s.lovelace,
      destAddrHex: s.addrHex, meta,
      pubkeyBytes: H.sessionKey.publicKeyBytes, signFn: H.sessionKey.signFn,
    });
    // Optimistic chaining: next tx spends this tx's output at index 0.
    H.session = { ...s, utxoHash: built.txHashHex, utxoIx: 0 };
    H.lastTx = built.txHashHex;
    if (H.ws && H.ws.readyState === 1) {
      H.ws.send(JSON.stringify({
        type: 'signed_tx', gametic: job.gametic, cmd: job.cmd,
        mem_hash: job.memHash, cbor_hex: built.cborHex,
      }));
    }
    renderSnap();
    renderSession();
  } catch (_) { /* tic already sent; fallback unaffected */ }
}
async function pumpSignQueue() {
  if (signQ.running) return;
  signQ.running = true;
  try {
    while (signQ.queued) {
      const job = signQ.queued;
      signQ.queued = null;
      await signOne(job);
    }
  } finally {
    signQ.running = false;
  }
}
function enqueueSignedTx(gametic, cmd, memHash) {
  if (!H.session || !H.sessionKey || H.sessionClosing || H.swept) return;
  signQ.queued = { gametic, cmd: { ...cmd }, memHash };
  pumpSignQueue().catch(() => { /* queue must never break the game loop */ });
}
async function waitSignIdle() {
  signQ.queued = null;
  while (signQ.running) {
    await new Promise((r) => setTimeout(r, 1));
    signQ.queued = null;
  }
}
async function sweepSession() {
  if (!H.session || !H.sessionKey || H.swept || !H.ws || H.ws.readyState !== 1) return false;
  H.sessionClosing = true;
  H.swept = true;
  await waitSignIdle();
  const session = H.session;
  const key = H.sessionKey;
  if (!session || !key || !session.returnAddrHex) return false;
  try {
    const txm = await loadCardanoTx();
    const meta = { g: H.lastGametic, h: H.hash, p: H.player ?? 0, sweep: 1 };
    const built = await txm.buildSignedZeroFeeTx({
      utxoHashHex: session.utxoHash, utxoIx: session.utxoIx, lovelace: session.lovelace,
      destAddrHex: session.returnAddrHex, meta,
      pubkeyBytes: key.publicKeyBytes, signFn: key.signFn,
    });
    H.session = { ...session, utxoHash: built.txHashHex, utxoIx: 0 };
    H.lastTx = built.txHashHex;
    if (H.ws && H.ws.readyState === 1) {
      H.ws.send(JSON.stringify({
        type: 'signed_tx', gametic: H.lastGametic, cmd: currentCmd(),
        mem_hash: H.hash, cbor_hex: built.cborHex,
      }));
      renderSnap();
    }
    return true;
  } catch (_) { return false; }
}
function renderRoomLink() {
  const row = hydraEls.hydraRoomRow;
  if (!row) return;
  if (H.solo) {
    row.classList.add('hidden');
  } else if (H.room) {
    H.roomLink = location.origin + location.pathname + '?room=' + encodeURIComponent(H.room);
    setHydraText('hHydraRoomLink', H.roomLink);
    row.classList.remove('hidden');
  } else {
    row.classList.add('hidden');
  }
}
function setHydraStatus(txt) { setHydraText('hHydraStatus', txt); }
function updateJoinLeave(busy) {
  if (hydraEls.btnHydraJoin) hydraEls.btnHydraJoin.classList.toggle('hidden', !!busy);
  if (hydraEls.btnHydraSolo) hydraEls.btnHydraSolo.classList.toggle('hidden', !!busy);
  if (hydraEls.btnHydraLeave) hydraEls.btnHydraLeave.classList.toggle('hidden', !busy);
}

async function pollStats() {
  if (document.hidden) {
    H.statsTimer = 0;
    return;
  }
  let ok = false;
  try {
    const ctl = typeof AbortController !== 'undefined' ? new AbortController() : null;
    const timer = ctl ? setTimeout(() => { try { ctl.abort(); } catch (_) { /* quiet */ } }, 5000) : 0;
    const r = await fetch(HYDRA_STATS_URL, { signal: ctl ? ctl.signal : undefined });
    if (timer) clearTimeout(timer);
    if (r.ok) {
      H.stats = await r.json();
      H.statsOk = true;
      H.statsLast = Date.now();
      ok = true;
    }
  } catch (_) { /* offline: stay quiet, back off below */ }
  if (!ok) H.statsOk = Date.now() - H.statsLast < 12000;
  renderStats();
  H.statsTimer = setTimeout(pollStats, ok ? 5000 : 15000);
}
document.addEventListener('visibilitychange', () => {
  if (!document.hidden && !H.statsTimer) pollStats();
});

function wsEndpoint() {
  const solo = !!H.solo;
  const room = solo ? '' : (sanitizeRoom(roomInputVal()) || sanitizeRoom(H.room));
  const netMode = H.netMode === 'coop' ? 'coop' : 'deathmatch';
  let url = HYDRA_WS_URL + (HYDRA_WS_URL.includes('?') ? '&' : '?') +
    'tx_mode=' + encodeURIComponent(H.txMode) + '&net_mode=' + encodeURIComponent(netMode);
  if (solo) url += '&mode=solo';
  else if (room) url += '&room=' + encodeURIComponent(room);
  return url;
}
function syncNetRadios(mode) {
  document.querySelectorAll('input[name="netMode"]').forEach((r) => { r.checked = r.value === mode; });
}
function applyNetMode(mode) {
  if (mode !== 'coop' && mode !== 'deathmatch') return;
  H.netMode = mode;
  syncNetRadios(mode);
}
function syncTxRadios(mode) {
  document.querySelectorAll('input[name="txMode"]').forEach((r) => { r.checked = r.value === mode; });
}
function applyTxMode(mode, notify) {
  if (mode !== 'per_frame' && mode !== 'checkpoint') return;
  H.txMode = mode;
  syncTxRadios(mode);
  if (notify && H.ws && H.ws.readyState === 1) {
    try { H.ws.send(JSON.stringify({ type: 'config', tx_mode: mode })); } catch (_) { /* quiet */ }
  }
}
function scheduleReconnect() {
  if (!H.intent || H.reconnectTimer) return;
  const delay = Math.min(3000 * (2 ** H.retries), 30000);
  H.retries++;
  H.reconnectTimer = setTimeout(() => {
    H.reconnectTimer = 0;
    if (H.intent && !(H.ws && H.ws.readyState <= 1)) connectHydra(false);
  }, delay);
}
function startPing() {
  stopPing();
  H.pingTimer = setInterval(() => {
    if (H.ws && H.ws.readyState === 1) {
      try { H.ws.send(JSON.stringify({ type: 'ping', ts: Date.now() })); } catch (_) { /* quiet */ }
    }
  }, 20000);
}
function stopPing() {
  if (H.pingTimer) { clearInterval(H.pingTimer); H.pingTimer = 0; }
}
function connectHydra(resetRetries, opts) {
  if (resetRetries) H.retries = 0;
  if (opts && opts.solo !== undefined) H.solo = !!opts.solo;
  if (H.ws && H.ws.readyState <= 1) return;
  H.intent = true;
  updateJoinLeave(true);
  renderPill();
  setHydraStatus(H.matched ? 'Matched P' + ((H.player ?? 0) + 1) : 'Connecting…');
  let ws;
  try {
    ws = new WebSocket(wsEndpoint());
  } catch (_) {
    setHydraStatus('Reconnecting…');
    scheduleReconnect();
    return;
  }
  H.ws = ws;
  ws.onopen = () => {
    H.retries = 0;
    if (!H.matched) setHydraStatus('Connected — in queue…');
    startPing();
  };
  ws.onmessage = (ev) => onHydraMessage(ev.data);
  ws.onerror = () => { /* quiet: onclose drives reconnect */ };
  ws.onclose = () => {
    exitNet().catch(() => { /* quiet */ });
    stopPing();
    if (H.ws === ws) H.ws = null;
    H.matched = false;
    resetSessionState();
    if (H.intent) {
      setHydraStatus('Reconnecting…');
      scheduleReconnect();
    } else {
      H.solo = false;
      H.peerConnected = null;
      setHydraStatus('Standby');
      updateJoinLeave(false);
      renderPill();
    }
  };
}
async function leaveHydra() {
  try { await exitNet(); } catch (_) { /* quiet: closing anyway */ }
  H.intent = false;
  H.retries = 0;
  if (H.reconnectTimer) { clearTimeout(H.reconnectTimer); H.reconnectTimer = 0; }
  stopPing();
  try { await sweepSession(); } catch (_) { /* quiet: closing anyway */ }
  const ws = H.ws;
  H.ws = null;
  if (ws) { try { ws.onclose = null; ws.close(); } catch (_) { /* quiet */ } }
  H.matched = false;
  H.solo = false;
  H.peerConnected = null;
  H.peer = null;
  H.room = '';
  H.roomLink = '';
  resetSessionState();
  setHydraStatus('Standby');
  updateJoinLeave(false);
  renderPeer();
  renderRoomLink();
  renderPill();
}
addEventListener('pagehide', () => { sweepSession().catch(() => { /* quiet */ }); });
function onHydraMessage(data) {
  let m;
  try { m = JSON.parse(data); } catch (_) { return; }
  if (!m || typeof m !== 'object') return;
  switch (m.type) {
    case 'queued':
      if (m.room) H.room = String(m.room);
      if (m.player !== undefined) H.player = m.player;
      if (m.solo !== undefined) H.solo = !!m.solo;
      if (m.net_mode) applyNetMode(m.net_mode);
      if (m.tx_mode) applyTxMode(m.tx_mode, false);
      setHydraStatus(H.solo ? 'Solo L2 · connecting…' : 'Waiting for P2 — copy room link below (or Leave & Play Solo)');
      renderRoomLink();
      renderPill();
      break;
    case 'matched':
      H.matched = true;
      if (m.room) H.room = String(m.room);
      if (m.player !== undefined) H.player = m.player;
      if (m.solo !== undefined) H.solo = !!m.solo;
      if (m.peer_connected !== undefined) H.peerConnected = !!m.peer_connected;
      if (m.head_open !== undefined) H.headOpen = !!m.head_open;
      if (m.net_mode) applyNetMode(m.net_mode);
      if (m.tx_mode) applyTxMode(m.tx_mode, false);
      if (H.solo) setHydraStatus('Solo L2 · matched');
      else if (H.peerConnected === false) setHydraStatus('Matched P' + ((H.player ?? 0) + 1) + ' · Waiting for P2 — copy room link below (or Leave & Play Solo)');
      else setHydraStatus('Matched P' + ((H.player ?? 0) + 1));
      renderRoomLink();
      renderHead();
      renderPeer();
      renderPill();
      if (H.headOpen === true) ensureSessionRegistered().catch(() => { /* fallback */ });
      // True 2P lockstep only on a full non-solo match (relay matched with
      // peer_connected:true). Solo matched stays in init()/tick() mode.
      if (!H.solo && m.peer_connected === true) netOnMatched();
      break;
    case 'peer_connected':
      H.peerConnected = true;
      if (!H.solo && H.matched) setHydraStatus('Matched P' + ((H.player ?? 0) + 1));
      renderPill();
      break;
    case 'match_ready':
      H.peerConnected = true;
      if (!H.solo && H.matched) setHydraStatus('Matched P' + ((H.player ?? 0) + 1));
      renderPill();
      // P0 dictates the agreed (net_mode, skill, map): P1 starts only now
      // (or after its 400 ms fallback) so both guests share one config.
      if (!H.solo && m.from === 0 && H.player === 1) {
        if (m.net_mode === 'coop' || m.net_mode === 'deathmatch') {
          NET.agreedMode = m.net_mode;
          applyNetMode(m.net_mode);
        }
        if (!NET.active) startNet(netCfgFor(NET.agreedMode || H.netMode)).catch(() => { /* quiet */ });
      }
      break;
    case 'net_pkt': {
      const seq = (typeof m.seq === 'number') ? m.seq : parseInt(String(m.seq), 10);
      const cmd = parseInt(String(m.data), 10);
      if (Number.isFinite(seq) && Number.isFinite(cmd) && seq >= 1 && seq >= NET.netTic) {
        NET.remoteCmds.set(seq, cmd | 0);
        NET.lastRemoteTs = performance.now();
        NET.stallStart = 0;
      }
      netView();
      break;
    }
    case 'session_funded': {
      const uh = String(m.utxo_hash || '');
      if (/^[0-9a-f]{64}$/i.test(uh) && m.addr_hex && m.return_addr_hex && H.sessionKey) {
        H.session = {
          utxoHash: uh.toLowerCase(),
          utxoIx: m.utxo_ix ?? 0,
          lovelace: m.lovelace,
          addrHex: String(m.addr_hex),
          returnAddrHex: String(m.return_addr_hex),
        };
        H.sessionDeclined = false;
        renderSession();
        setHydraStatus((H.solo ? 'Solo L2 · ' : '') + 'Browser-Signed (Ed25519) · ' + shortId(H.session.addrHex));
      }
      break;
    }
    case 'session_declined':
    case 'session_rate_limited':
      H.sessionDeclined = true;
      H.session = null;
      renderSession();
      setHydraStatus('Session declined — tic fallback');
      break;
    case 'config_ack':
      if (m.tx_mode) applyTxMode(m.tx_mode, false);
      break;
    case 'peer_input':
      H.peer = { player: m.player, gametic: m.gametic, cmd: m.cmd || null, mem_hash: m.mem_hash || '' };
      renderPeer();
      break;
    case 'l2_submitted':
      if (m.tx_id) H.lastTx = String(m.tx_id);
      renderSnap();
      break;
    case 'snapshot_confirmed':
      H.snap = m.snapshot;
      H.snapMs = m.latency_ms;
      if (m.confirmed_total !== undefined && m.confirmed_total !== null) H.confirmed = m.confirmed_total;
      if (m.tx_id) H.lastTx = String(m.tx_id);
      renderSnap();
      renderStats();
      break;
    case 'peer_left':
      H.matched = false;
      H.peer = null;
      exitNet().catch(() => { /* quiet */ });
      setHydraStatus('Peer left' + (m.reason ? ' (' + String(m.reason).slice(0, 24) + ')' : '') + ' — waiting…');
      renderPeer();
      break;
    case 'error': {
      const msg = String(m.message || 'unknown');
      if (/session/i.test(msg)) {
        H.sessionDeclined = true;
        H.session = null;
        renderSession();
      }
      setHydraStatus('Error: ' + msg.slice(0, 60));
      break;
    }
    default:
      break; // pong and anything else: ignore quietly
  }
}

// Current input state as the shared 5-field command.
function currentCmd() {
  const has = (...cs) => cs.some((c) => activeCodes.has(c));
  const run = has(182);
  let fwd = 0;
  if (has(173, 105)) fwd += run ? 100 : 50;
  if (has(175, 116)) fwd -= run ? 100 : 50;
  let side = 0;
  if (has(44)) side -= 50;
  if (has(46)) side += 50;
  if (held.has('KeyA')) side -= 50;
  if (held.has('KeyD')) side += 50;
  let ang = 0;
  if (held.has('ArrowLeft')) ang -= 320;
  if (held.has('ArrowRight')) ang += 320;
  const vt = virtTurnNow();
  if (vt.left) ang -= 320;
  if (vt.right) ang += 320;
  let btns = 0;
  if (has(157)) btns |= 1;
  if (has(32)) btns |= 2;
  for (let w = 49; w <= 55; w++) if (has(w)) btns |= 4 | ((w - 49) << 3); // BT_CHANGE | i<<BT_WEAPONSHIFT
  return {
    player_slot: H.player === null || H.player === undefined ? 0 : H.player,
    forwardmove: fwd, sidemove: side, angleturn: ang, buttons: btns,
  };
}
function cyrb53hex(bytes, seed) {
  let h1 = 0xdeadbeef ^ seed, h2 = 0x41c6ce57 ^ seed;
  for (let i = 0; i < bytes.length; i++) {
    const ch = bytes[i];
    h1 = Math.imul(h1 ^ ch, 2654435761);
    h2 = Math.imul(h2 ^ ch, 1597334677);
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507) ^ Math.imul(h2 ^ (h2 >>> 13), 3266489909);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507) ^ Math.imul(h1 ^ (h1 >>> 13), 3266489909);
  return (h2 >>> 0).toString(16).padStart(8, '0') + (h1 >>> 0).toString(16).padStart(8, '0');
}
// Fast non-blocking 64-hex mix over a sampled framebuffer + tic/cmd state.
function fastMemHash(fb, gametic, cmd) {
  const sample = new Uint8Array(256);
  const step = Math.max(1, Math.floor(fb.length / 256));
  for (let i = 0; i < 256; i++) sample[i] = fb[i * step];
  sample[240] = gametic & 255;
  sample[241] = (gametic >> 8) & 255;
  sample[242] = (gametic >> 16) & 255;
  sample[243] = (gametic >> 24) & 255;
  sample[244] = (cmd.forwardmove + 128) & 255;
  sample[245] = (cmd.sidemove + 128) & 255;
  sample[246] = (cmd.angleturn >> 4) & 255;
  sample[247] = cmd.buttons & 255;
  return cyrb53hex(sample, 0) + cyrb53hex(sample, 1) + cyrb53hex(sample, 2) + cyrb53hex(sample, 3);
}
// Real SHA-256 over a strided sample, refreshed every 35 tics (async, off the frame path).
function refreshHashReal() {
  if (H.hashPending || !guest) return;
  H.hashPending = true;
  try {
    const [fbPtr] = guest.fb_info();
    const mem = new Uint8Array(guest.memory.buffer);
    const sample = new Uint8Array(4096);
    for (let i = 0; i < 4096; i++) sample[i] = mem[fbPtr + i * 64];
    sha256hex(sample).then((h) => { H.hash = h; renderPeer(); })
      .catch(() => { /* quiet */ })
      .finally(() => { H.hashPending = false; });
  } catch (_) {
    H.hashPending = false;
  }
}
function hydraSendTic(gametic, force) {
  H.lastGametic = gametic;
  const ws = H.ws;
  if (!H.intent || !H.matched || !ws || ws.readyState !== 1 || !guest) return;
  const now = performance.now();
  if (!force && now - H.lastSendTs < 1000 / 35) return; // cap relay at 35 Hz even if uncapped
  try {
    const cmd = currentCmd();
    const [fbPtr] = guest.fb_info();
    const fb = new Uint8Array(guest.memory.buffer, fbPtr, FB_W * FB_H * 4);
    H.hash = fastMemHash(fb, gametic, cmd);
    if (gametic % 35 === 0) refreshHashReal();
    ws.send(JSON.stringify({
      type: 'tic', gametic, cmd, mem_hash: H.hash,
      commit_l2: H.txMode === 'per_frame',
    }));
    H.lastSendTs = now;
    if (H.txMode === 'checkpoint' && gametic % 35 === 0) {
      ws.send(JSON.stringify({ type: 'checkpoint', gametic, cmd, mem_hash: H.hash }));
    }
    if (H.txMode === 'per_frame' || gametic % 35 === 0) {
      enqueueSignedTx(gametic, cmd, H.hash);
    }
    if (gametic % 35 === 0) renderPeer();
  } catch (_) { /* relay must never break the game loop */ }
}
function doTick() {
  guest.tick(++tic);
  pumpAudio();
  hydraSendTic(tic);
}

// Hydra wiring: auto-join only from an explicit ?solo=1 / ?room=CODE invite;
// a casual load (neither param) stays in standby with no WebSocket.
const initRoom = sanitizeRoom(pageParams.get('room'));
if (hydraEls.hydraRoom && initRoom) {
  hydraEls.hydraRoom.value = initRoom;
}
if (hydraEls.btnHydraSolo) hydraEls.btnHydraSolo.addEventListener('click', () => connectHydra(true, { solo: true }));
if (hydraEls.btnHydraJoin) hydraEls.btnHydraJoin.addEventListener('click', () => connectHydra(true, { solo: false }));
if (hydraEls.btnHydraLeave) hydraEls.btnHydraLeave.addEventListener('click', leaveHydra);
if (hydraEls.hydraRoom) {
  hydraEls.hydraRoom.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') connectHydra(true, { solo: false });
  });
}
document.querySelectorAll('input[name="txMode"]').forEach((r) => {
  r.addEventListener('change', () => { if (r.checked) applyTxMode(r.value, true); });
});
document.querySelectorAll('input[name="netMode"]').forEach((r) => {
  r.addEventListener('change', () => { if (r.checked) applyNetMode(r.value); });
});
if (hydraEls.btnHydraShare) {
  hydraEls.btnHydraShare.addEventListener('click', async () => {
    const btn = hydraEls.btnHydraShare;
    try {
      if (navigator.share) { await navigator.share({ title: 'DOOM Hydra L2', url: H.roomLink }); return; }
      throw new Error('no share');
    } catch (_) {
      try {
        await navigator.clipboard.writeText(H.roomLink);
        btn.textContent = 'Copied';
        setTimeout(() => { btn.textContent = 'Share'; }, 1400);
      } catch (_) { /* link text remains selectable */ }
    }
  });
}
if (hydraEls.btnHydraCopy) {
  hydraEls.btnHydraCopy.addEventListener('click', async () => {
    const btn = hydraEls.btnHydraCopy;
    try {
      await navigator.clipboard.writeText(H.roomLink);
      btn.textContent = 'Copied';
      setTimeout(() => { btn.textContent = 'Copy'; }, 1400);
    } catch (_) { /* clipboard unavailable: link text remains selectable */ }
  });
}
if (hydraEls.hydraPill) {
  hydraEls.hydraPill.addEventListener('click', () => {
    hudEl.classList.add('open');
    const sec = $('hydraSection');
    if (sec) sec.scrollIntoView({ block: 'nearest' });
    const join = hydraEls.btnHydraJoin;
    const target = (join && !join.classList.contains('hidden')) ? join
      : (hydraEls.btnHydraSolo && !hydraEls.btnHydraSolo.classList.contains('hidden') ? hydraEls.btnHydraSolo : hydraEls.btnHydraLeave);
    if (target) { try { target.focus({ preventScroll: true }); } catch (_) { target.focus(); } }
  });
}
pollStats();
if (pageParams.get('solo') === '1') connectHydra(true, { solo: true });
else if (initRoom) connectHydra(true, { solo: false });

// ---------------- Main loop ----------------

let tic = 0;
let lastTs = 0;
let acc = 0;
let fpsEma = 0;
let hudTimer = 0;
let frames = 0;

function frame(ts) {
  requestAnimationFrame(frame);
  if (!guest) return;
  const dt = lastTs ? ts - lastTs : 0;
  lastTs = ts;
  if (dt > 0) fpsEma = fpsEma * 0.9 + (1000 / dt) * 0.1;
  acc += dt;
  if (NET.pending && !NET.active && !NET.starting && netGuestReady()) {
    startNet(NET.pending).catch(() => { /* quiet */ });
  }
  if (NET.active) {
    const step = 1000 / 35;
    let n = 0;
    while (acc >= step && n < 5) { netStep(); acc -= step; n++; }
    if (n === 5) acc = 0;
  } else if (uncapped) {
    // One tic per rendered frame (guest runs as fast as JS allows).
    doTick();
    acc = 0;
  } else {
    const step = 1000 / 35;
    let n = 0;
    while (acc >= step && n < 5) { doTick(); acc -= step; n++; }
    if (n === 5) acc = 0;
  }
  renderFrame(guest);
  frames++;
  if (frames === 12) {
    // One-shot pixel probe for headless smoke tests.
    try {
      const px = new Uint8Array(4);
      gl.readPixels(canvas.width >> 1, canvas.height >> 1, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, px);
      document.body.dataset.centerPixel = [...px].join(',');
      window.__doomCenterPixel = [...px];
    } catch (_) { /* probe optional */ }
  }
  window.__doomFps = fpsEma;
  window.__doomTics = tic;
  if (ts - hudTimer > 250 && hudEl.classList.contains('open')) {
    hudTimer = ts;
    $('hFps').textContent = fpsEma.toFixed(1);
    $('hTics').textContent = String(tic);
  }
  if (frames % 90 === 0 && hudEl.classList.contains('open')) {
    const [fbPtr] = guest.fb_info();
    const copy = new Uint8Array(guest.memory.buffer).slice(fbPtr, fbPtr + FB_W * FB_H * 4);
    sha256hex(copy).then((h) => { $('hFbSha').textContent = h; });
  }
}

// ---------------- Boot ----------------

(async () => {
  try {
    window.__doomBootMode = 'live';
    const bootEl = $('hBootMode');
    if (bootEl) bootEl.textContent = 'UPLC→WASM (live JIT)';
    const wadPromise = loadWad();
    wadPromise.catch(() => { /* awaited below; avoid unhandled rejection on early bail */ });
    if (wantsPrecompiled()) {
      try {
        setStatus('loading precompiled guest (fast-boot)…');
        const fastMs = await tryPrecompiledGuest();
        window.__doomBootMode = 'fast-boot';
        if (bootEl) bootEl.textContent = 'UPLC→WASM (fast-boot)';
        $('hCompileMs').textContent = fastMs.toFixed(1) + ' ms (precompiled)';
        $('hFlatSha').textContent = '— (precompiled)';
      } catch (_) {
        guestModule = null; // graceful fallback to live JIT below
        guestBytes = null;
      }
    }
    if (!guestModule) {
      setStatus('loading doom_guest.flat + freedoom1.wad…');
      let flat = await fetchBytes('doom_guest.flat');
      $('hFlatSha').textContent = await sha256hex(flat);
      setStatus('compiling UPLC → WASM in your browser…');
      await new Promise((r) => requestAnimationFrame(r));
      const { guest: bytes, compileMs } = await compileFlatInBrowser(flat);
      flat = null; // drop flat right after the in-browser compile
      guestBytes = bytes;
      $('hCompileMs').textContent = compileMs.toFixed(1) + ' ms (' + bytes.length.toLocaleString() + ' bytes)';
    }
    wadBytes = await wadPromise;
    setStatus('instantiating guest…');
    const { ex, jitMs } = await makeGuest();
    guest = ex;
    syncHeldKeys();
    $('hJitMs').textContent = jitMs.toFixed(1) + ' ms';
    setStatus('');
    window.__doomReady = true;
    document.body.dataset.ready = '1';
    requestAnimationFrame(frame);
  } catch (err) {
    setStatus('error: ' + err.message);
  }
})();
