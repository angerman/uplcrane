// Browser-signed ephemeral Conway transactions for the Hydra L2 DOOM
// player. Zero dependencies, pure ES module.
//
// Treasury of correctness: Blake2b-256 (RFC 7693), Ed25519 (RFC 8032,
// WebCrypto first with a BigInt pure-JS fallback), and a minimal
// deterministic CBOR encoder producing exactly the layout Hydra
// accepts: [body, witness_set, is_valid=true, aux] with the aux map
// {1337: meta} and its Blake2b hash pinned in the body.

const TE = new TextEncoder();

// ---------------------------------------------------------------- hex
export function hexToBytes(hex) {
  if (hex instanceof Uint8Array) return hex;
  const h = String(hex).replace(/^0x/, '');
  if (h.length % 2) throw new Error('odd-length hex string');
  const out = new Uint8Array(h.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(h.slice(i * 2, i * 2 + 2), 16);
  return out;
}
export function bytesToHex(bytes) {
  let s = '';
  for (const b of bytes) s += b.toString(16).padStart(2, '0');
  return s;
}
const concatBytes = (parts) => {
  let n = 0;
  for (const p of parts) n += p.length;
  const out = new Uint8Array(n);
  let o = 0;
  for (const p of parts) { out.set(p, o); o += p.length; }
  return out;
};

// ------------------------------------------------------------- Blake2b
const B2_IV = [
  0x6a09e667f3bcc908n, 0xbb67ae8584caa73bn, 0x3c6ef372fe94f82bn, 0xa54ff53a5f1d36f1n,
  0x510e527fade682d1n, 0x9b05688c2b3e6c1fn, 0x1f83d9abfb41bd6bn, 0x5be0cd19137e2179n,
];
const B2_SIGMA = [
  [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
  [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
  [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
  [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
  [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
  [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
  [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
  [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
  [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
  [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];
const M64 = (1n << 64n) - 1n;
const rotr64 = (x, n) => ((x >> BigInt(n)) | (x << BigInt(64 - n))) & M64;
function b2Compress(h, block, t, last) {
  const m = new Array(16);
  for (let i = 0; i < 16; i++) {
    let w = 0n;
    for (let j = 0; j < 8; j++) w |= BigInt(block[i * 8 + j]) << (8n * BigInt(j));
    m[i] = w;
  }
  const v = [...h, ...B2_IV];
  v[12] ^= t & M64; v[13] ^= (t >> 64n) & M64;
  if (last) v[14] ^= M64;
  const G = (a, b, c, d, x, y) => {
    v[a] = (v[a] + v[b] + x) & M64; v[d] = rotr64(v[d] ^ v[a], 32);
    v[c] = (v[c] + v[d]) & M64; v[b] = rotr64(v[b] ^ v[c], 24);
    v[a] = (v[a] + v[b] + y) & M64; v[d] = rotr64(v[d] ^ v[a], 16);
    v[c] = (v[c] + v[d]) & M64; v[b] = rotr64(v[b] ^ v[c], 63);
  };
  for (let r = 0; r < 12; r++) {
    const s = B2_SIGMA[r % 10];
    G(0, 4, 8, 12, m[s[0]], m[s[1]]); G(1, 5, 9, 13, m[s[2]], m[s[3]]);
    G(2, 6, 10, 14, m[s[4]], m[s[5]]); G(3, 7, 11, 15, m[s[6]], m[s[7]]);
    G(0, 5, 10, 15, m[s[8]], m[s[9]]); G(1, 6, 11, 12, m[s[10]], m[s[11]]);
    G(2, 7, 8, 13, m[s[12]], m[s[13]]); G(3, 4, 9, 14, m[s[14]], m[s[15]]);
  }
  for (let i = 0; i < 8; i++) h[i] ^= v[i] ^ v[i + 8];
}
// Blake2b with 32-byte output, unkeyed (RFC 7693).
export function blake2b256(input) {
  const data = input instanceof Uint8Array ? input : TE.encode(String(input));
  const h = [...B2_IV];
  h[0] ^= 0x01010000n ^ 32n; // digest_length=32, key_length=0, fanout=1, depth=1
  let t = 0n;
  let off = 0;
  // Process all but the final block; the final block is zero-padded and
  // its real length lives only in the counter t.
  while (data.length - off > 128) {
    t += 128n;
    b2Compress(h, data.subarray(off, off + 128), t, false);
    off += 128;
  }
  const lastBlock = new Uint8Array(128);
  const rem = data.length - off;
  lastBlock.set(data.subarray(off));
  t += BigInt(rem);
  b2Compress(h, lastBlock, t, true);
  const out = new Uint8Array(32);
  for (let i = 0; i < 4; i++) {
    let w = h[i];
    for (let j = 0; j < 8; j++) { out[i * 8 + j] = Number(w & 0xffn); w >>= 8n; }
  }
  return out;
}

// --------------------------------------------------------------- SHA-512
// Only needed by the pure-JS Ed25519 fallback when WebCrypto's digest
// is unavailable too. Compact BigInt implementation (FIPS 180-4).
const S512_K = [
  0x428a2f98d728ae22n, 0x7137449123ef65cdn, 0xb5c0fbcfec4d3b2fn, 0xe9b5dba58189dbbcn,
  0x3956c25bf348b538n, 0x59f111f1b605d019n, 0x923f82a4af194f9bn, 0xab1c5ed5da6d8118n,
  0xd807aa98a3030242n, 0x12835b0145706fben, 0x243185be4ee4b28cn, 0x550c7dc3d5ffb4e2n,
  0x72be5d74f27b896fn, 0x80deb1fe3b1696b1n, 0x9bdc06a725c71235n, 0xc19bf174cf692694n,
  0xe49b69c19ef14ad2n, 0xefbe4786384f25e3n, 0x0fc19dc68b8cd5b5n, 0x240ca1cc77ac9c65n,
  0x2de92c6f592b0275n, 0x4a7484aa6ea6e483n, 0x5cb0a9dcbd41fbd4n, 0x76f988da831153b5n,
  0x983e5152ee66dfabn, 0xa831c66d2db43210n, 0xb00327c898fb213fn, 0xbf597fc7beef0ee4n,
  0xc6e00bf33da88fc2n, 0xd5a79147930aa725n, 0x06ca6351e003826fn, 0x142929670a0e6e70n,
  0x27b70a8546d22ffcn, 0x2e1b21385c26c926n, 0x4d2c6dfc5ac42aedn, 0x53380d139d95b3dfn,
  0x650a73548baf63den, 0x766a0abb3c77b2a8n, 0x81c2c92e47edaee6n, 0x92722c851482353bn,
  0xa2bfe8a14cf10364n, 0xa81a664bbc423001n, 0xc24b8b70d0f89791n, 0xc76c51a30654be30n,
  0xd192e819d6ef5218n, 0xd69906245565a910n, 0xf40e35855771202an, 0x106aa07032bbd1b8n,
  0x19a4c116b8d2d0c8n, 0x1e376c085141ab53n, 0x2748774cdf8eeb99n, 0x34b0bcb5e19b48a8n,
  0x391c0cb3c5c95a63n, 0x4ed8aa4ae3418acbn, 0x5b9cca4f7763e373n, 0x682e6ff3d6b2b8a3n,
  0x748f82ee5defb2fcn, 0x78a5636f43172f60n, 0x84c87814a1f0ab72n, 0x8cc702081a6439ecn,
  0x90befffa23631e28n, 0xa4506cebde82bde9n, 0xbef9a3f7b2c67915n, 0xc67178f2e372532bn,
  0xca273eceea26619cn, 0xd186b8c721c0c207n, 0xeada7dd6cde0eb1en, 0xf57d4f7fee6ed178n,
  0x06f067aa72176fban, 0x0a637dc5a2c898a6n, 0x113f9804bef90daen, 0x1b710b35131c471bn,
  0x28db77f523047d84n, 0x32caab7b40c72493n, 0x3c9ebe0a15c9bebcn, 0x431d67c49c100d4cn,
  0x4cc5d4becb3e42b6n, 0x597f299cfc657e2an, 0x5fcb6fab3ad6faecn, 0x6c44198c4a475817n,
];
const S512_H0 = [
  0x6a09e667f3bcc908n, 0xbb67ae8584caa73bn, 0x3c6ef372fe94f82bn, 0xa54ff53a5f1d36f1n,
  0x510e527fade682d1n, 0x9b05688c2b3e6c1fn, 0x1f83d9abfb41bd6bn, 0x5be0cd19137e2179n,
];
export function sha512Pure(input) {
  const data = input instanceof Uint8Array ? input : TE.encode(String(input));
  const rotr = (x, n) => ((x >> BigInt(n)) | (x << BigInt(64 - n))) & M64;
  const bitLen = BigInt(data.length) * 8n;
  const padded = new Uint8Array((((data.length + 9 + 127) >> 7) << 7));
  padded.set(data);
  padded[data.length] = 0x80;
  const dv = new DataView(padded.buffer);
  dv.setUint32(padded.length - 4, Number(bitLen & 0xffffffffn));
  dv.setUint32(padded.length - 8, Number((bitLen >> 32n) & 0xffffffffn));
  const H = [...S512_H0];
  const w = new Array(80);
  for (let off = 0; off < padded.length; off += 128) {
    for (let i = 0; i < 16; i++) w[i] = dv.getBigUint64(off + i * 8);
    for (let i = 16; i < 80; i++) {
      const s0 = rotr(w[i - 15], 1) ^ rotr(w[i - 15], 8) ^ (w[i - 15] >> 7n);
      const s1 = rotr(w[i - 2], 19) ^ rotr(w[i - 2], 61) ^ (w[i - 2] >> 6n);
      w[i] = (w[i - 16] + s0 + w[i - 7] + s1) & M64;
    }
    let [a, b, c, d, e, f, g, h] = H;
    for (let i = 0; i < 80; i++) {
      const S1 = rotr(e, 14) ^ rotr(e, 18) ^ rotr(e, 41);
      const ch = (e & f) ^ (~e & M64 & g);
      const t1 = (h + S1 + ch + S512_K[i] + w[i]) & M64;
      const S0 = rotr(a, 28) ^ rotr(a, 34) ^ rotr(a, 39);
      const maj = (a & b) ^ (a & c) ^ (b & c);
      const t2 = (S0 + maj) & M64;
      h = g; g = f; f = e; e = (d + t1) & M64;
      d = c; c = b; b = a; a = (t1 + t2) & M64;
    }
    H[0] = (H[0] + a) & M64; H[1] = (H[1] + b) & M64; H[2] = (H[2] + c) & M64; H[3] = (H[3] + d) & M64;
    H[4] = (H[4] + e) & M64; H[5] = (H[5] + f) & M64; H[6] = (H[6] + g) & M64; H[7] = (H[7] + h) & M64;
  }
  const out = new Uint8Array(64);
  const odv = new DataView(out.buffer);
  for (let i = 0; i < 8; i++) odv.setBigUint64(i * 8, H[i]);
  return out;
}
async function sha512(input) {
  if (globalThis.crypto?.subtle) {
    try { return new Uint8Array(await crypto.subtle.digest('SHA-512', input)); } catch (_) { /* fall through */ }
  }
  return sha512Pure(input);
}

// ------------------------------------------------- Ed25519 (pure JS core)
// Twisted Edwards curve -x^2 + y^2 = 1 + d x^2 y^2 over GF(2^255-19),
// affine coordinates with BigInt. Slow but dependency-free; only used
// when WebCrypto Ed25519 is unavailable (e.g. older Safari).
const Q = 2n ** 255n - 19n;
const L = 2n ** 252n + 27742317777372353535851937790883648493n;
const modQ = (x) => ((x % Q) + Q) % Q;
function modPowQ(base, exp) {
  let b = modQ(base), r = 1n, e = exp;
  while (e > 0n) { if (e & 1n) r = (r * b) % Q; b = (b * b) % Q; e >>= 1n; }
  return r;
}
const invQ = (x) => modPowQ(x, Q - 2n);
const D = modQ(-121665n * invQ(121666n));
const I = modPowQ(2n, (Q - 1n) / 4n);
function xRecover(y) {
  const xx = modQ((y * y - 1n) * invQ(modQ(D * y * y + 1n)));
  let x = modPowQ(xx, (Q + 3n) / 8n);
  if (modQ(x * x - xx) !== 0n) x = modQ(x * I);
  if (modQ(x * x - xx) !== 0n) throw new Error('invalid point encoding');
  return x;
}
function decodePoint(bytes) {
  if (bytes.length !== 32) throw new Error('point must be 32 bytes');
  let y = 0n;
  for (let i = 31; i >= 0; i--) y = (y << 8n) | BigInt(bytes[i]);
  const sign = (y >> 255n) & 1n;
  y &= (1n << 255n) - 1n;
  let x = xRecover(y);
  if ((x & 1n) !== sign) x = modQ(-x);
  return { x, y };
}
function encodePoint(P) {
  const out = new Uint8Array(32);
  let y = modQ(P.y) | ((modQ(P.x) & 1n) << 255n);
  for (let i = 0; i < 32; i++) { out[i] = Number(y & 0xffn); y >>= 8n; }
  return out;
}
function pointAdd(P, Rr) {
  const a = modQ(P.x * Rr.x), b = modQ(P.y * Rr.y), c = modQ(P.x * Rr.y), d = modQ(P.y * Rr.x);
  const t = modQ(D * a * b);
  return {
    x: modQ((c + d) * invQ(modQ(1n + t))),
    y: modQ((b + a) * invQ(modQ(1n - t))),
  };
}
function scalarMult(P, e) {
  let r = { x: 0n, y: 1n }, b = P, k = e;
  while (k > 0n) {
    if (k & 1n) r = pointAdd(r, b);
    b = pointAdd(b, b);
    k >>= 1n;
  }
  return r;
}
const BASE = decodePoint(new Uint8Array([0x58, ...new Array(31).fill(0x66)]));
function clampScalar(h32) {
  const a = new Uint8Array(h32);
  a[0] &= 248; a[31] &= 63; a[31] |= 64;
  let v = 0n;
  for (let i = 31; i >= 0; i--) v = (v << 8n) | BigInt(a[i]);
  return v;
}
function leInt(bytes) {
  let v = 0n;
  for (let i = bytes.length - 1; i >= 0; i--) v = (v << 8n) | BigInt(bytes[i]);
  return v;
}
function intToLE(v, len) {
  const out = new Uint8Array(len);
  let x = v;
  for (let i = 0; i < len; i++) { out[i] = Number(x & 0xffn); x >>= 8n; }
  return out;
}
export function ed25519PublicKeyPure(seed32) {
  const h = sha512Pure(seed32);
  return encodePoint(scalarMult(BASE, clampScalar(h.subarray(0, 32))));
}
export function ed25519SignPure(seed32, msg) {
  const m = msg instanceof Uint8Array ? msg : TE.encode(String(msg));
  const h = sha512Pure(seed32);
  const a = clampScalar(h.subarray(0, 32));
  const prefix = h.subarray(32, 64);
  const A = encodePoint(scalarMult(BASE, a));
  const r = leInt(sha512Pure(concatBytes([prefix, m]))) % L;
  const R = encodePoint(scalarMult(BASE, r));
  const k = leInt(sha512Pure(concatBytes([R, A, m]))) % L;
  const S = (r + k * a) % L;
  return concatBytes([R, intToLE(S, 32)]);
}
export function ed25519VerifyPure(pub32, msg, sig64) {
  try {
    if (pub32.length !== 32 || sig64.length !== 64) return false;
    const m = msg instanceof Uint8Array ? msg : TE.encode(String(msg));
    const A = decodePoint(pub32);
    const R = decodePoint(sig64.subarray(0, 32));
    const S = leInt(sig64.subarray(32, 64));
    if (S >= L) return false;
    const k = leInt(sha512Pure(concatBytes([sig64.subarray(0, 32), pub32, m]))) % L;
    const left = encodePoint(scalarMult(BASE, S));
    const right = encodePoint(pointAdd(R, scalarMult(A, k)));
    return bytesToHex(left) === bytesToHex(right);
  } catch (_) { return false; }
}

// Ephemeral session key: WebCrypto Ed25519 when available (Safari 17+ /
// Chrome 137+), pure-JS fallback otherwise.
export async function createEphemeralKey() {
  const subtle = globalThis.crypto?.subtle;
  if (subtle?.generateKey) {
    try {
      const kp = await subtle.generateKey({ name: 'Ed25519' }, true, ['sign', 'verify']);
      const raw = new Uint8Array(await subtle.exportKey('raw', kp.publicKey));
      if (raw.length === 32) {
        return {
          kind: 'webcrypto',
          publicKeyBytes: raw,
          signFn: async (msg) => new Uint8Array(await subtle.sign('Ed25519', kp.privateKey, msg)),
        };
      }
    } catch (_) { /* fall through to the pure-JS path */ }
  }
  const rnd = globalThis.crypto?.getRandomValues;
  if (!rnd) throw new Error('no randomness source for ephemeral key');
  const seed = new Uint8Array(32);
  rnd.call(globalThis.crypto, seed);
  return {
    kind: 'pure-js',
    publicKeyBytes: ed25519PublicKeyPure(seed),
    privateKeyBytes: seed,
    signFn: (msg) => ed25519SignPure(seed, msg),
  };
}
export async function verifyEd25519(pub32, msg, sig64) {
  const subtle = globalThis.crypto?.subtle;
  if (subtle?.importKey) {
    try {
      const key = await subtle.importKey('raw', pub32, { name: 'Ed25519' }, false, ['verify']);
      return await subtle.verify('Ed25519', key, sig64, msg);
    } catch (_) { /* fall through */ }
  }
  return ed25519VerifyPure(pub32, msg, sig64);
}

// ------------------------------------------------------------------ CBOR
export class CborTag {
  constructor(tag, value) { this.tag = tag; this.value = value; }
}
function cborHead(major, arg) {
  if (typeof arg === 'bigint' && arg < 4294967296n) arg = Number(arg);
  const m = major << 5;
  if (arg < 24) return new Uint8Array([m | arg]);
  if (arg < 256) return new Uint8Array([m | 24, arg]);
  if (arg < 65536) {
    const b = new Uint8Array(3); const dv = new DataView(b.buffer);
    b[0] = m | 25; dv.setUint16(1, arg); return b;
  }
  if (arg < 4294967296) {
    const b = new Uint8Array(5); const dv = new DataView(b.buffer);
    b[0] = m | 26; dv.setUint32(1, arg); return b;
  }
  const b = new Uint8Array(9); const dv = new DataView(b.buffer);
  b[0] = m | 27; dv.setBigUint64(1, BigInt(arg)); return b;
}
export function encodeCbor(v) {
  if (v instanceof CborTag) return concatBytes([cborHead(6, v.tag), encodeCbor(v.value)]);
  if (v === null || v === undefined) return new Uint8Array([0xf6]);
  if (v === true) return new Uint8Array([0xf5]);
  if (v === false) return new Uint8Array([0xf4]);
  if (typeof v === 'bigint' || (typeof v === 'number' && Number.isInteger(v))) {
    const n = BigInt(v);
    return n >= 0n ? cborHead(0, n) : cborHead(1, -1n - n);
  }
  if (v instanceof Uint8Array) return concatBytes([cborHead(2, v.length), v]);
  if (typeof v === 'string') {
    const b = TE.encode(v);
    return concatBytes([cborHead(3, b.length), b]);
  }
  if (Array.isArray(v)) return concatBytes([cborHead(4, v.length), ...v.map(encodeCbor)]);
  if (v instanceof Map) {
    const parts = [cborHead(5, v.size)];
    for (const [k, val] of v) parts.push(encodeCbor(k), encodeCbor(val));
    return concatBytes(parts);
  }
  if (typeof v === 'object') {
    const entries = Object.entries(v);
    const parts = [cborHead(5, entries.length)];
    for (const [k, val] of entries) parts.push(encodeCbor(k), encodeCbor(val));
    return concatBytes(parts);
  }
  throw new Error('cannot CBOR-encode value of type ' + typeof v);
}

function truncateUtf8(s, maxBytes) {
  let out = '', n = 0;
  for (const ch of s) {
    const len = TE.encode(ch).length;
    if (n + len > maxBytes) break;
    out += ch; n += len;
  }
  return out;
}
function sanitizeMeta(v) {
  if (typeof v === 'string') return truncateUtf8(v, 64);
  if (typeof v === 'number') {
    if (!Number.isFinite(v)) throw new Error('meta number must be finite');
    return Math.trunc(v);
  }
  if (Array.isArray(v)) return v.map(sanitizeMeta);
  if (v && typeof v === 'object' && !(v instanceof Uint8Array)) {
    const o = {};
    for (const [k, val] of Object.entries(v)) o[k] = sanitizeMeta(val);
    return o;
  }
  return v;
}

// ------------------------------------------------------- Conway tx build
/**
 * Build + sign a zero-fee Conway transaction spending one UTxO at
 * `utxoHashHex/utxoIx` paying `lovelace` to `destAddrHex`, carrying
 * aux metadata {1337: meta}. `signFn(txHashBytes)` must produce a
 * 64-byte Ed25519 signature (see createEphemeralKey).
 */
export async function buildSignedZeroFeeTx(opts) {
  const { utxoHashHex, utxoIx = 0, lovelace, destAddrHex, meta, pubkeyBytes, signFn } = opts;
  const hashBytes = hexToBytes(utxoHashHex);
  if (hashBytes.length !== 32) throw new Error('utxo hash must be 32 bytes');
  const destBytes = hexToBytes(destAddrHex);
  if (!destBytes.length) throw new Error('destination address must be non-empty');
  const pub = hexToBytes(pubkeyBytes);
  if (pub.length !== 32) throw new Error('pubkey must be 32 bytes');
  if (typeof signFn !== 'function') throw new Error('signFn is required');
  const fee_lovelace = BigInt(lovelace);
  if (fee_lovelace < 0n) throw new Error('lovelace must be non-negative');

  const auxBytes = encodeCbor(new Map([[1337, sanitizeMeta(meta ?? {})]]));
  const auxHash = blake2b256(auxBytes);

  const body = new Map([
    [0, new CborTag(258, [[hashBytes, utxoIx]])],
    [1, [[destBytes, fee_lovelace]]],
    [2, 0],
    [7, auxHash],
  ]);
  const bodyRaw = encodeCbor(body);
  const txHash = blake2b256(bodyRaw);
  const sig = new Uint8Array(await signFn(txHash));
  if (sig.length !== 64) throw new Error('signature must be 64 bytes');

  const wsRaw = encodeCbor(new Map([[0, new CborTag(258, [[pub, sig]])]]));
  const cbor = concatBytes([new Uint8Array([0x84]), bodyRaw, wsRaw, new Uint8Array([0xf5]), auxBytes]);
  return {
    txHashHex: bytesToHex(txHash),
    txHash,
    cborHex: bytesToHex(cbor),
    cbor,
    auxHashHex: bytesToHex(auxHash),
  };
}
