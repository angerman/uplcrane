// Node benchmark: compile guest .wasm, run DEMO1 tics, verify parity REF.
// Usage: node doom/web/bench_node.mjs [tics] [wasm_path]
import fs from 'node:fs';
import crypto from 'node:crypto';

const REF_GAMETIC = 1958;
const REF_FB_SHA256 = 'e1763d711afedc0d47f327a7dd7094eaf210f64d2355d4add5d688477004d82e';
const N = parseInt(process.argv[2] || '2000', 10);
const wasmPath = process.argv[3] || '/tmp/doom_guest.wasm';

const bytes = fs.readFileSync(wasmPath);
const wad = fs.readFileSync(new URL('../assets/freedoom1.wad', import.meta.url));
console.log(`wasm_bytes=${bytes.length}`);
let t0 = performance.now();
const mod = await WebAssembly.compile(bytes);
console.log(`compile_ms=${(performance.now() - t0).toFixed(1)}`);
t0 = performance.now();
const inst = await WebAssembly.instantiate(mod, {});
console.log(`instantiate_ms=${(performance.now() - t0).toFixed(1)}`);
const ex = inst.exports;
t0 = performance.now();
new Uint8Array(ex.memory.buffer).set(wad, 16 * 1024 * 1024);
ex.init(16 * 1024 * 1024, wad.length);
console.log(`init_ms=${(performance.now() - t0).toFixed(1)} err=${ex.last_error()}`);
// warmup + sustained FPS over remaining tics
const WARM = Math.min(200, N);
t0 = performance.now();
for (let i = 1; i <= WARM; i++) ex.tick(i);
const warmMs = performance.now() - t0;
t0 = performance.now();
for (let i = WARM + 1; i <= N; i++) ex.tick(i);
const runMs = performance.now() - t0;
const rest = N - WARM;
console.log(`warmup_tics=${WARM} warmup_ms=${warmMs.toFixed(1)}`);
console.log(`sustained_tics=${rest} run_ms=${runMs.toFixed(1)} v8_fps=${(rest / (runMs / 1000)).toFixed(1)}`);
const [fb, gametic] = ex.fb_info();
const fbBytes = new Uint8Array(ex.memory.buffer).subarray(fb, fb + 320 * 200 * 4);
const sha = crypto.createHash('sha256').update(fbBytes).digest('hex');
console.log(`gametic=${gametic} REF_GAMETIC=${REF_GAMETIC} match=${gametic === REF_GAMETIC && N === 2000}`);
console.log(`fb_sha256=${sha}`);
console.log(`REF_FB_SHA256=${REF_FB_SHA256} match=${sha === REF_FB_SHA256}`);
console.log(`err=${ex.last_error()}`);
