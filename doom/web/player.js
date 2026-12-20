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

async function sha256hex(buf) {
  const digest = await crypto.subtle.digest('SHA-256', buf);
  return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, '0')).join('');
}

async function fetchBytes(url) {
  const r = await fetch(url);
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
  guestModule = await WebAssembly.compile(guestBytes);
  const jitMs = performance.now() - t0;
  const inst = await WebAssembly.instantiate(guestModule, {});
  const ex = inst.exports;
  new Uint8Array(ex.memory.buffer).set(wadBytes, WAD_ADDR);
  ex.init(WAD_ADDR, wadBytes.length);
  const err = ex.last_error();
  if (err !== 0) throw new Error('guest init error code ' + err);
  return { ex, jitMs };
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
  const w = Math.round(innerWidth * dpr), h = Math.round(innerHeight * dpr);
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
// Guest key codes (verified against doom_guest_kbd.flat):
// arrows 172-175 (170s aliases 105='i' fwd / 116='t' back also work),
// Ctrl 157 fire, Space 32 use, Shift 182 run, Esc 27, Enter 13,
// Tab 9 automap, digits '1'-'7' = 49-55 weapons.

let guest = null; // exports of the live guest instance

function sendKey(code, down) {
  if (!guest) return;
  if (down) guest.key_down(code); else guest.key_up(code);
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
  const codes = KEYMAP[e.code];
  if (!codes) return;
  e.preventDefault();
  if (e.repeat || held.has(e.code)) return;
  held.add(e.code);
  for (const c of codes) sendKey(c, true);
});
addEventListener('keyup', (e) => {
  const codes = KEYMAP[e.code];
  if (!codes) return;
  held.delete(e.code);
  for (const c of codes) sendKey(c, false);
});
addEventListener('blur', () => {
  for (const code of held) for (const c of KEYMAP[code] || []) sendKey(c, false);
  held.clear();
});

// Mouse: hold to fire.
let mouseFire = false;
canvas.addEventListener('pointerdown', (e) => {
  if (e.pointerType === 'mouse' && e.button === 0) { mouseFire = true; sendKey(157, true); }
});
addEventListener('pointerup', (e) => {
  if (mouseFire && e.pointerType === 'mouse') { mouseFire = false; sendKey(157, false); }
});

// Touch controls: hold-to-press buttons.
const touchEl = $('touch');
function bindTouchButton(btn) {
  const codes = btn.dataset.codes.split(',').map(Number);
  const down = (e) => { e.preventDefault(); btn.classList.add('active'); for (const c of codes) sendKey(c, true); };
  const up = (e) => { e.preventDefault(); btn.classList.remove('active'); for (const c of codes) sendKey(c, false); };
  btn.addEventListener('pointerdown', down);
  btn.addEventListener('pointerup', up);
  btn.addEventListener('pointercancel', up);
  btn.addEventListener('pointerleave', up);
  btn.addEventListener('contextmenu', (e) => e.preventDefault());
}
document.querySelectorAll('.tbtn').forEach(bindTouchButton);
const coarse = matchMedia('(pointer: coarse)').matches || 'ontouchstart' in window;
if (coarse) touchEl.classList.add('on');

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
    setStatus('');
  } catch (err) {
    setStatus('error: ' + err.message);
  }
});

// ---------------- HUD ----------------

const hudEl = $('hud');
$('hudToggle').addEventListener('click', () => hudEl.classList.toggle('open'));
$('btnTouch').addEventListener('click', () => touchEl.classList.toggle('on'));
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
  if (uncapped) {
    // One tic per rendered frame (guest runs as fast as JS allows).
    guest.tick(++tic);
    acc = 0;
  } else {
    const step = 1000 / 35;
    let n = 0;
    while (acc >= step && n < 5) { guest.tick(++tic); acc -= step; n++; }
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
  if (ts - hudTimer > 250 && hudEl.classList.contains('open')) {
    hudTimer = ts;
    $('hFps').textContent = fpsEma.toFixed(1);
    $('hTics').textContent = String(tic);
    window.__doomFps = fpsEma;
    window.__doomTics = tic;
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
    setStatus('loading doom_guest.flat + freedoom1.wad…');
    const [flat, wad] = await Promise.all([fetchBytes('doom_guest.flat'), loadWad()]);
    wadBytes = wad;
    $('hFlatSha').textContent = await sha256hex(flat);
    setStatus('compiling UPLC → WASM in your browser…');
    await new Promise((r) => requestAnimationFrame(r));
    const { guest: bytes, compileMs } = await compileFlatInBrowser(flat);
    guestBytes = bytes;
    $('hCompileMs').textContent = compileMs.toFixed(1) + ' ms (' + bytes.length.toLocaleString() + ' bytes)';
    setStatus('instantiating guest…');
    const { ex, jitMs } = await makeGuest();
    guest = ex;
    $('hJitMs').textContent = jitMs.toFixed(1) + ' ms';
    setStatus('');
    window.__doomReady = true;
    document.body.dataset.ready = '1';
    requestAnimationFrame(frame);
  } catch (err) {
    setStatus('error: ' + err.message);
  }
})();
