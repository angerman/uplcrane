#!/usr/bin/env python3
"""
Hardened single-file loopback 2P matchmaker & Hydra L2 relay for play.doom.uplc.dev.

Security & stealth invariants:
- Binds strictly to 127.0.0.1:4500 (reached only via outbound-only cloudflared).
- Zero upstream/indexer/IP/port/project_id leakage in headers, payloads, errors, or /stats.
- Strict Origin allowlist for WebSocket upgrades.
- Per-IP connection & message rate limits with bounded tracking table.
- Max WebSocket frame size (64 KiB) and idle room reaping.
- Reads Cardano payment keys via systemd LoadCredential directory (no world-readable keys).
"""

import asyncio
import base64
import collections
import hashlib
import json
import os
import re
import secrets
import statistics
import struct
import sys
import time
import urllib.parse
from pathlib import Path
from typing import Dict, List, Optional, Tuple

import cbor2
from cbor2 import CBORTag
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

LISTEN_HOST = os.environ.get("DOOM_RELAY_HOST", "127.0.0.1")
LISTEN_PORT = int(os.environ.get("DOOM_RELAY_PORT", "4500"))
HEAD_COUNT = int(os.environ.get("DOOM_HEAD_COUNT", "4"))
BASE_API_PORT = int(os.environ.get("DOOM_BASE_API_PORT", "4100"))
CRED_DIR = Path(os.environ.get("CREDENTIALS_DIRECTORY", "/srv/hydra-doom/keys"))

ALLOWED_ORIGINS = frozenset({
    "https://play.doom.uplc.dev",
    "https://doom.uplc.dev",
})

MAX_FRAME_BYTES = 65536
MAX_CONNS_PER_IP = 4
MAX_MSGS_PER_SEC = 120.0
MSG_BURST = 240.0
MAX_HTTP_PER_SEC = 10.0
HTTP_BURST = 30.0
MAX_TRACKED_IPS = 4096
WAITING_IDLE_SEC = 120.0
ACTIVE_IDLE_SEC = 180.0
SESSION_FUND_LOVELACE = 1_000_000
MIN_POOL_UTXO_LOVELACE = 3_000_000
SESSION_FUND_COOLDOWN_SEC = 30.0
MAX_SIGNED_TX_HEX_CHARS = 16384
MAX_PENDING_TXS = 2048
MAX_NET_PKT_CHARS = 4096
ROOM_CODE_RE = re.compile(r"^[A-Za-z0-9_-]{1,32}$")
VALID_NET_MODES = frozenset({"coop", "deathmatch"})
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


# ---------------------------------------------------------------------------
# Minimal RFC 6455 WebSocket helpers (server + loopback client)
# ---------------------------------------------------------------------------

class WsClosed(Exception):
    pass


class WsTooBig(Exception):
    pass


def _ws_frame(opcode: int, payload: bytes, mask: bool = False) -> bytes:
    n = len(payload)
    b0 = 0x80 | opcode
    mbit = 0x80 if mask else 0x00
    if n < 126:
        hdr = bytes([b0, mbit | n])
    elif n < 65536:
        hdr = struct.pack("!BBH", b0, mbit | 126, n)
    else:
        hdr = struct.pack("!BBQ", b0, mbit | 127, n)
    if mask:
        m = os.urandom(4)
        return hdr + m + bytes(b ^ m[i & 3] for i, b in enumerate(payload))
    return hdr + payload


async def _ws_read_msg(reader: asyncio.StreamReader, writer: asyncio.StreamWriter, max_bytes: int) -> str:
    frag_buf = bytearray()
    while True:
        hdr = await reader.readexactly(2)
        fin = (hdr[0] & 0x80) != 0
        opcode = hdr[0] & 0x0F
        masked = (hdr[1] & 0x80) != 0
        length = hdr[1] & 0x7F
        if length == 126:
            length = struct.unpack("!H", await reader.readexactly(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", await reader.readexactly(8))[0]
        if length > max_bytes or len(frag_buf) + length > max_bytes:
            raise WsTooBig()
        mask_key = await reader.readexactly(4) if masked else None
        payload = await reader.readexactly(length)
        if mask_key:
            payload = bytes(b ^ mask_key[i & 3] for i, b in enumerate(payload))
        if opcode == 8:
            raise WsClosed()
        if opcode == 9:
            writer.write(_ws_frame(10, payload, mask=False))
            await writer.drain()
            continue
        if opcode == 10:
            continue
        if opcode in (0, 1):
            frag_buf.extend(payload)
            if fin:
                return frag_buf.decode("utf-8")
        else:
            raise WsClosed()


# ---------------------------------------------------------------------------
# Token-bucket rate limiter (bounded memory)
# ---------------------------------------------------------------------------

class RateLimiter:
    def __init__(self, rate: float, burst: float, max_keys: int = MAX_TRACKED_IPS):
        self.rate = rate
        self.burst = burst
        self.max_keys = max_keys
        self._buckets: "collections.OrderedDict[str, Tuple[float, float]]" = collections.OrderedDict()

    def allow(self, key: str, now: Optional[float] = None) -> bool:
        t = time.monotonic() if now is None else now
        tokens, last = self._buckets.get(key, (self.burst, t))
        tokens = min(self.burst, tokens + max(0.0, t - last) * self.rate)
        allowed = tokens >= 1.0
        if allowed:
            tokens -= 1.0
        self._buckets[key] = (tokens, t)
        self._buckets.move_to_end(key)
        while len(self._buckets) > self.max_keys:
            self._buckets.popitem(last=False)
        return allowed


# ---------------------------------------------------------------------------
# Minimal Conway zero-fee L2 self-spend tx builder (metadata label 1337)
# ---------------------------------------------------------------------------

def _bech32_decode(addr: str) -> bytes:
    """Decode bech32 Shelley address into raw payment address bytes."""
    charset = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"
    pos = addr.rfind("1")
    assert pos > 0
    hrp = addr[:pos].lower()
    data = [charset.index(c) for c in addr[pos + 1:].lower()]
    # Strip 6-char checksum and convert 5-bit groups to 8-bit bytes.
    payload = data[:-6]
    acc, bits, out = 0, 0, bytearray()
    for v in payload:
        acc = (acc << 5) | v
        bits += 5
        while bits >= 8:
            bits -= 8
            out.append((acc >> bits) & 0xFF)
    assert hrp in ("addr_test", "addr")
    return bytes(out)


def _is_hex(s: str) -> bool:
    return bool(s) and (len(s) % 2 == 0) and all(c in "0123456789abcdefABCDEF" for c in s)


def _cbor_skip(data: bytes, i: int) -> int:
    if i >= len(data):
        raise ValueError("truncated")
    maj = data[i] >> 5
    add = data[i] & 0x1F
    i += 1
    if add < 24:
        val = add
    elif add == 24:
        if i >= len(data):
            raise ValueError("truncated")
        val = data[i]
        i += 1
    elif add == 25:
        if i + 2 > len(data):
            raise ValueError("truncated")
        val = int.from_bytes(data[i:i + 2], "big")
        i += 2
    elif add == 26:
        if i + 4 > len(data):
            raise ValueError("truncated")
        val = int.from_bytes(data[i:i + 4], "big")
        i += 4
    elif add == 27:
        if i + 8 > len(data):
            raise ValueError("truncated")
        val = int.from_bytes(data[i:i + 8], "big")
        i += 8
    elif add == 31:
        if maj in (2, 3, 4):
            while i < len(data) and data[i] != 0xFF:
                i = _cbor_skip(data, i)
            if i >= len(data):
                raise ValueError("unterminated indef")
            return i + 1
        if maj == 5:
            while i < len(data) and data[i] != 0xFF:
                i = _cbor_skip(data, i)
                i = _cbor_skip(data, i)
            if i >= len(data):
                raise ValueError("unterminated indef map")
            return i + 1
        raise ValueError("invalid indef major")
    else:
        raise ValueError("invalid additional info")

    if maj in (0, 1, 7):
        return i
    if maj in (2, 3):
        end = i + val
        if end > len(data):
            raise ValueError("truncated bytes/text")
        return end
    if maj == 4:
        for _ in range(val):
            i = _cbor_skip(data, i)
        return i
    if maj == 5:
        for _ in range(val):
            i = _cbor_skip(data, i)
            i = _cbor_skip(data, i)
        return i
    if maj == 6:
        return _cbor_skip(data, i)
    raise ValueError("invalid major")


def extract_conway_tx_hash(tx_bytes: bytes) -> str:
    """Validate 4-element Conway tx CBOR envelope and return blake2b-256(raw_body)."""
    if len(tx_bytes) < 5 or tx_bytes[0] != 0x84:
        raise ValueError("expected 4-element Conway tx array")
    body_end = _cbor_skip(tx_bytes, 1)
    body_raw = tx_bytes[1:body_end]
    # Ensure remaining 3 envelope items are syntactically valid and no trailing bytes exist.
    idx = body_end
    for _ in range(3):
        idx = _cbor_skip(tx_bytes, idx)
    if idx != len(tx_bytes):
        raise ValueError("trailing bytes after tx envelope")
    body_obj = cbor2.loads(body_raw)
    if not isinstance(body_obj, dict) or 0 not in body_obj or 1 not in body_obj:
        raise ValueError("invalid tx body map")
    return hashlib.blake2b(body_raw, digest_size=32).hexdigest()


def _cbor_metadata_value(v):
    if isinstance(v, str):
        b = v.encode("utf-8")
        return b[:64].decode("utf-8", errors="ignore")
    if isinstance(v, int):
        return v
    if isinstance(v, dict):
        return {_cbor_metadata_value(str(k)): _cbor_metadata_value(val) for k, val in v.items()}
    return str(v)[:64]


class PartyWallet:
    def __init__(self, head_idx: int, side: str, cred_dir: Path):
        self.head_idx = head_idx
        self.side = side
        self.loaded = False
        self.sk: Optional[Ed25519PrivateKey] = None
        self.vk: Optional[bytes] = None
        self.addr: str = ""
        self.addr_bytes: bytes = b""
        # Look for flat LoadCredential names first (h1-a-cardano.sk), then nested dir layout.
        candidates = [
            (
                cred_dir / f"h{head_idx}-{side}-cardano.sk",
                cred_dir / f"h{head_idx}-{side}-cardano.vk",
                cred_dir / f"h{head_idx}-{side}-cardano.addr",
            ),
            (
                cred_dir / f"head{head_idx}" / f"{side}-cardano.sk",
                cred_dir / f"head{head_idx}" / f"{side}-cardano.vk",
                cred_dir / f"head{head_idx}" / f"{side}-cardano.addr",
            ),
        ]
        for sk_p, vk_p, addr_p in candidates:
            if sk_p.is_file() and vk_p.is_file() and addr_p.is_file():
                sk_raw = cbor2.loads(bytes.fromhex(json.loads(sk_p.read_text())["cborHex"]))
                vk_raw = cbor2.loads(bytes.fromhex(json.loads(vk_p.read_text())["cborHex"]))
                self.sk = Ed25519PrivateKey.from_private_bytes(sk_raw)
                self.vk = vk_raw
                self.addr = addr_p.read_text().strip()
                self.addr_bytes = _bech32_decode(self.addr)
                self.loaded = True
                break

    def build_zero_fee_tx(self, tx_in_hash_hex: str, tx_in_ix: int, lovelace: int, meta: dict) -> Tuple[str, str]:
        """Build & sign a zero-fee Conway L2 self-spend tx carrying label 1337 metadata."""
        assert self.loaded and self.sk is not None and self.vk is not None
        aux = {1337: _cbor_metadata_value(meta)}
        aux_bytes = cbor2.dumps(aux)
        aux_hash = hashlib.blake2b(aux_bytes, digest_size=32).digest()
        body = {
            0: CBORTag(258, [[bytes.fromhex(tx_in_hash_hex), int(tx_in_ix)]]),
            1: [[self.addr_bytes, int(lovelace)]],
            2: 0,  # zero L2 fee
            7: aux_hash,
        }
        body_raw = cbor2.dumps(body)
        tx_hash = hashlib.blake2b(body_raw, digest_size=32).digest()
        sig = self.sk.sign(tx_hash)
        ws = {0: CBORTag(258, [[self.vk, sig]])}
        raw = b"\x84" + body_raw + cbor2.dumps(ws) + b"\xf5" + aux_bytes
        return tx_hash.hex(), raw.hex()

    def build_session_fund_tx(
        self,
        tx_in_hash_hex: str,
        tx_in_ix: int,
        lovelace: int,
        dest_addr_bytes: bytes,
        fund_lovelace: int = SESSION_FUND_LOVELACE,
    ) -> Tuple[str, str]:
        """Build & sign a zero-fee Conway L2 split tx: out[0]=session addr, out[1]=party change."""
        assert self.loaded and self.sk is not None and self.vk is not None
        assert lovelace >= MIN_POOL_UTXO_LOVELACE and len(dest_addr_bytes) == 29
        change = lovelace - fund_lovelace
        body = {
            0: CBORTag(258, [[bytes.fromhex(tx_in_hash_hex), int(tx_in_ix)]]),
            1: [[dest_addr_bytes, int(fund_lovelace)], [self.addr_bytes, int(change)]],
            2: 0,  # zero L2 fee
        }
        body_raw = cbor2.dumps(body)
        tx_hash = hashlib.blake2b(body_raw, digest_size=32).digest()
        sig = self.sk.sign(tx_hash)
        ws = {0: CBORTag(258, [[self.vk, sig]])}
        tx_raw = b"\x84" + body_raw + cbor2.dumps(ws) + b"\xf5\xf6"
        return tx_hash.hex(), tx_raw.hex()


# ---------------------------------------------------------------------------
# Hydra loopback head adapter (never exposed publicly)
# ---------------------------------------------------------------------------

class HydraPartyConn:
    def __init__(self, head_idx: int, side: str, port: int, wallet: PartyWallet, on_event):
        self.head_idx = head_idx
        self.side = side
        self.port = port
        self.wallet = wallet
        self.on_event = on_event
        self.reader: Optional[asyncio.StreamReader] = None
        self.writer: Optional[asyncio.StreamWriter] = None
        self.connected = False
        self.head_status = "Unknown"
        self.head_id: Optional[str] = None
        self.utxos: Dict[str, int] = {}  # "txhash#ix" -> lovelace (owned by self.wallet.addr)
        self.pending_utxo: Optional[Tuple[str, int, int]] = None  # optimistic chain head
        self.pending_txs: "collections.OrderedDict[str, float]" = collections.OrderedDict()
        self.tx_rooms: "collections.OrderedDict[str, str]" = collections.OrderedDict()
        self.tx_waiters: Dict[str, "asyncio.Future[bool]"] = {}
        self._lock = asyncio.Lock()

    async def run_forever(self):
        while True:
            try:
                await self._connect_and_read()
            except Exception:
                self.connected = False
                self.head_status = "Offline"
                self.reader = None
                self.writer = None
                await asyncio.sleep(3.0)

    async def _connect_and_read(self):
        reader, writer = await asyncio.open_connection("127.0.0.1", self.port)
        key = base64.b64encode(os.urandom(16)).decode()
        req = (
            "GET /?history=no HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{self.port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        )
        writer.write(req.encode())
        await writer.drain()
        raw_hdr = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=10)
        if b"101" not in raw_hdr.splitlines()[0]:
            writer.close()
            raise WsClosed()
        self.reader = reader
        self.writer = writer
        self.connected = True
        while True:
            text = await _ws_read_msg(reader, writer, 4 * 1024 * 1024)
            try:
                msg = json.loads(text)
            except Exception:
                continue
            self._handle_msg(msg)

    def _update_utxos(self, snap_utxo: dict):
        mine: Dict[str, int] = {}
        if isinstance(snap_utxo, dict) and self.wallet.addr:
            for ref, out in snap_utxo.items():
                if not isinstance(out, dict):
                    continue
                if out.get("address") == self.wallet.addr:
                    val = out.get("value") or {}
                    ada = val.get("lovelace")
                    # Pick pure-lovelace UTxOs so self-spend balancing is exact.
                    if isinstance(ada, int) and len(val) == 1 and ada >= 1_000_000:
                        mine[ref] = ada
        self.utxos = mine
        if self.pending_utxo is not None:
            ref = f"{self.pending_utxo[0]}#{self.pending_utxo[1]}"
            if ref in mine:
                self.pending_utxo = None
            elif not mine:
                self.pending_utxo = None

    async def _fetch_head_id(self):
        import urllib.request
        def _get(path):
            with urllib.request.urlopen(f"http://127.0.0.1:{self.port}{path}", timeout=3.0) as resp:
                return json.loads(resp.read().decode("utf-8", errors="ignore"))
        try:
            doc = await asyncio.to_thread(_get, "/head")
            hid = (doc.get("contents") or {}).get("headId")
            if isinstance(hid, str) and hid:
                self.head_id = hid
            if self.head_status == "Open":
                utxo_doc = await asyncio.to_thread(_get, "/snapshot/utxo")
                if isinstance(utxo_doc, dict):
                    self._update_utxos(utxo_doc)
        except Exception:
            pass

    async def _refresh_utxos(self):
        import urllib.request
        def _get():
            with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/snapshot/utxo", timeout=3.0) as resp:
                return json.loads(resp.read().decode("utf-8", errors="ignore"))
        try:
            utxo_doc = await asyncio.to_thread(_get)
            if isinstance(utxo_doc, dict):
                self._update_utxos(utxo_doc)
        except Exception:
            pass

    def _handle_msg(self, msg: dict):
        tag = msg.get("tag")
        if tag == "Greetings":
            self.head_status = str(msg.get("headStatus") or "Unknown")
            self._update_utxos(msg.get("snapshotUtxo") or {})
            hid = msg.get("headId")
            if isinstance(hid, str) and hid:
                self.head_id = hid
            elif self.head_status == "Open" and not self.head_id:
                asyncio.get_running_loop().create_task(self._fetch_head_id())
            elif self.head_status != "Open":
                self.head_id = None
        elif tag == "HeadIsOpen":
            self.head_status = "Open"
            hid = msg.get("headId")
            if isinstance(hid, str) and hid:
                self.head_id = hid
            self._update_utxos(msg.get("utxo") or {})
        elif tag == "HeadIsInitializing":
            self.head_status = "Initializing"
            hid = msg.get("headId")
            if isinstance(hid, str) and hid:
                self.head_id = hid
        elif tag == "HeadIsClosed":
            self.head_status = "Closed"
            self.pending_utxo = None
            self.pending_txs.clear()
            self.tx_rooms.clear()
        elif tag == "ReadyToFanout":
            self.head_status = "FanoutPossible"
        elif tag == "HeadIsFinalized":
            self.head_status = "Finalized"
            self.head_id = None
            self.utxos.clear()
            self.pending_utxo = None
            self.pending_txs.clear()
            self.tx_rooms.clear()
        elif tag == "SnapshotConfirmed":
            snap = msg.get("snapshot") or {}
            merged = dict(snap.get("utxo") or {})
            merged.update(snap.get("utxoToCommit") or {})
            if merged:
                self._update_utxos(merged)
            tx_ids = []
            for tx in snap.get("confirmed") or []:
                tid = tx.get("txId") if isinstance(tx, dict) else (tx if isinstance(tx, str) else None)
                if tid:
                    tx_ids.append(tid)
                    fut = self.tx_waiters.pop(tid, None)
                    if fut is not None and not fut.done():
                        fut.set_result(True)
            self.on_event(self.head_idx, self.side, "SnapshotConfirmed", {
                "snapshot": snap.get("number", 0),
                "tx_ids": tx_ids,
            })
        elif tag == "TxInvalid":
            tx = msg.get("transaction") or {}
            tid = tx.get("txId") if isinstance(tx, dict) else None
            if tid:
                self.pending_txs.pop(tid, None)
                self.tx_rooms.pop(tid, None)
                fut = self.tx_waiters.pop(tid, None)
                if fut is not None and not fut.done():
                    fut.set_result(False)
            # Reset optimistic chain head so next submit re-syncs from confirmed snapshot.
            self.pending_utxo = None
        elif tag == "HeadIsAborted":
            self.head_status = "Idle"
            self.head_id = None
            self.pending_utxo = None
            self.pending_txs.clear()
            self.tx_rooms.clear()

    def _track_pending_tx(self, tx_hash: str, room_id: Optional[str] = None):
        self.pending_txs[tx_hash] = time.monotonic()
        self.pending_txs.move_to_end(tx_hash)
        while len(self.pending_txs) > MAX_PENDING_TXS:
            self.pending_txs.popitem(last=False)
        if room_id:
            self.tx_rooms[tx_hash] = room_id
            self.tx_rooms.move_to_end(tx_hash)
            while len(self.tx_rooms) > MAX_PENDING_TXS:
                self.tx_rooms.popitem(last=False)

    def _pick_party_utxo(self) -> Optional[Tuple[str, int, int]]:
        if self.pending_utxo is not None:
            return self.pending_utxo
        if not self.utxos:
            return None
        # Pick the largest pure-lovelace UTxO so session funding never fragments into dust.
        ref, ada = max(self.utxos.items(), key=lambda kv: kv[1])
        tx_h, ix_s = ref.split("#", 1)
        return tx_h, int(ix_s), ada

    async def fund_session(self, dest_addr_bytes: bytes, room_id: Optional[str] = None) -> Tuple[Optional[dict], Optional[str]]:
        if not self.connected or self.head_status != "Open" or not self.wallet.loaded or self.writer is None:
            return None, "head not open"
        async with self._lock:
            if not self.connected or self.head_status != "Open" or not self.wallet.loaded or self.writer is None:
                return None, "head not open"
            if self.pending_utxo is None and not self.utxos:
                await self._refresh_utxos()
            chosen = self._pick_party_utxo()
            if chosen is None or chosen[2] < MIN_POOL_UTXO_LOVELACE:
                return None, "insufficient party pool utxo"
            tx_h, tx_ix, ada = chosen
            new_hash, cbor_hex = self.wallet.build_session_fund_tx(
                tx_h, tx_ix, ada, dest_addr_bytes, SESSION_FUND_LOVELACE
            )
            fut: "asyncio.Future[bool]" = asyncio.get_running_loop().create_future()
            self.tx_waiters[new_hash] = fut
            payload = json.dumps({
                "tag": "NewTx",
                "transaction": {
                    "type": "Tx ConwayEra",
                    "description": "",
                    "cborHex": cbor_hex,
                },
            }).encode("utf-8")
            try:
                self.writer.write(_ws_frame(1, payload, mask=True))
                await self.writer.drain()
            except Exception:
                self.tx_waiters.pop(new_hash, None)
                return None, "submit failed"
            self.pending_utxo = (new_hash, 1, ada - SESSION_FUND_LOVELACE)
            self._track_pending_tx(new_hash, room_id)
        try:
            ok = await asyncio.wait_for(fut, timeout=2.0)
            if not ok:
                return None, "session funding rejected"
        except asyncio.TimeoutError:
            self.tx_waiters.pop(new_hash, None)
        return {
            "type": "session_funded",
            "utxo_hash": new_hash,
            "utxo_ix": 0,
            "lovelace": SESSION_FUND_LOVELACE,
            "addr_hex": dest_addr_bytes.hex(),
            "return_addr_hex": self.wallet.addr_bytes.hex(),
        }, None

    async def forward_signed_tx(self, tx_hash: str, cbor_hex: str, room_id: Optional[str] = None) -> bool:
        if not self.connected or self.head_status != "Open" or self.writer is None:
            return False
        payload = json.dumps({
            "tag": "NewTx",
            "transaction": {
                "type": "Tx ConwayEra",
                "cborHex": cbor_hex,
            },
        }).encode("utf-8")
        async with self._lock:
            if not self.connected or self.head_status != "Open" or self.writer is None:
                return False
            try:
                self.writer.write(_ws_frame(1, payload, mask=True))
                await self.writer.drain()
            except Exception:
                return False
            self._track_pending_tx(tx_hash, room_id)
        return True

    async def submit_l2_checkpoint(self, meta: dict, room_id: Optional[str] = None) -> Optional[str]:
        if not self.connected or self.head_status != "Open" or not self.wallet.loaded or self.writer is None:
            return None
        async with self._lock:
            if not self.connected or self.head_status != "Open" or not self.wallet.loaded or self.writer is None:
                return None
            if self.pending_utxo is None and not self.utxos:
                await self._refresh_utxos()
            chosen = self._pick_party_utxo()
            if chosen is None:
                return None
            tx_h, tx_ix, ada = chosen
            new_hash, cbor_hex = self.wallet.build_zero_fee_tx(tx_h, tx_ix, ada, meta)
            payload = json.dumps({
                "tag": "NewTx",
                "transaction": {
                    "type": "Tx ConwayEra",
                    "description": "",
                    "cborHex": cbor_hex,
                },
            }).encode("utf-8")
            try:
                self.writer.write(_ws_frame(1, payload, mask=True))
                await self.writer.drain()
            except Exception:
                return None
            self.pending_utxo = (new_hash, 0, ada)
            self._track_pending_tx(new_hash, room_id)
            return new_hash


class HeadPair:
    def __init__(self, idx: int, on_snapshot):
        self.idx = idx
        self.on_snapshot = on_snapshot
        base = BASE_API_PORT + (idx - 1) * 100
        self.a = HydraPartyConn(idx, "a", base + 1, PartyWallet(idx, "a", CRED_DIR), self._event)
        self.b = HydraPartyConn(idx, "b", base + 2, PartyWallet(idx, "b", CRED_DIR), self._event)
        self.room_ids: set = set()
        self.seen_snapshots: set = set()

    def _event(self, head_idx: int, side: str, kind: str, data: dict):
        if kind == "SnapshotConfirmed":
            sn = data.get("snapshot", 0)
            key = (sn, tuple(data.get("tx_ids") or []))
            if key in self.seen_snapshots:
                return
            self.seen_snapshots.add(key)
            if len(self.seen_snapshots) > 2048:
                self.seen_snapshots.clear()
            # Measure latency from earliest matching pending tx on either side.
            now = time.monotonic()
            lat_ms = None
            target_rooms: set = set()
            for tid in data.get("tx_ids") or []:
                for conn in (self.a, self.b):
                    t0 = conn.pending_txs.pop(tid, None)
                    if t0 is not None:
                        lat_ms = round((now - t0) * 1000.0, 2)
                    rid = conn.tx_rooms.pop(tid, None)
                    if rid:
                        target_rooms.add(rid)
            self.on_snapshot(self, sn, data.get("tx_ids") or [], lat_ms, target_rooms)

    @property
    def is_active(self) -> bool:
        return self.a.connected and self.b.connected

    @property
    def is_open(self) -> bool:
        return self.a.head_status == "Open" and self.b.head_status == "Open"

    def party(self, player: int) -> HydraPartyConn:
        return self.a if player == 0 else self.b


# ---------------------------------------------------------------------------
# Room & Matchmaker
# ---------------------------------------------------------------------------

class ClientConn:
    def __init__(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter, ip: str):
        self.reader = reader
        self.writer = writer
        self.ip = ip
        self.player: int = 0
        self.room: Optional["Room"] = None
        self.tx_mode: str = "checkpoint"  # "checkpoint" | "per_frame"
        self.net_mode: str = "deathmatch"  # "coop" | "deathmatch"
        self.last_active = time.monotonic()
        self.limiter = RateLimiter(MAX_MSGS_PER_SEC, MSG_BURST, max_keys=1)

    async def send_json(self, obj: dict):
        data = json.dumps(obj, separators=(",", ":")).encode("utf-8")
        if len(data) > MAX_FRAME_BYTES:
            return
        self.writer.write(_ws_frame(1, data, mask=False))
        await self.writer.drain()

    async def close(self):
        try:
            self.writer.write(_ws_frame(8, b"", mask=False))
            await self.writer.drain()
        except Exception:
            pass
        try:
            self.writer.close()
        except Exception:
            pass


class Room:
    def __init__(self, room_id: str, head: HeadPair, solo: bool = False, party_slot: int = 0):
        self.id = room_id
        self.head = head
        self.solo = solo
        self.party_slot = party_slot
        self.players: List[Optional[ClientConn]] = [None, None]
        self.created_at = time.monotonic()
        self.last_active = self.created_at

    def party_for(self, player: int) -> HydraPartyConn:
        return self.head.party(self.party_slot if self.solo else player)

    @property
    def count(self) -> int:
        return sum(1 for p in self.players if p is not None)

    @property
    def is_full(self) -> bool:
        return (not self.solo) and self.players[0] is not None and self.players[1] is not None

    async def broadcast(self, obj: dict):
        for p in self.players:
            if p is not None:
                try:
                    await p.send_json(obj)
                except Exception:
                    pass


class RelayServer:
    def __init__(self):
        self.heads = [HeadPair(i, self._on_snapshot) for i in range(1, HEAD_COUNT + 1)]
        self.rooms: Dict[str, Room] = {}
        self.waiting_room_id: Optional[str] = None
        self.ip_conns: Dict[str, int] = {}
        self.http_limiter = RateLimiter(MAX_HTTP_PER_SEC, HTTP_BURST)
        self.session_fund_limiter = RateLimiter(1.0 / SESSION_FUND_COOLDOWN_SEC, 1.0)
        # Telemetry (sanitized; zero internal URLs/identities).
        self.total_confirmed_txs = 0
        self.peak_tps = 0.0
        self.recent_tx_times: "collections.deque[float]" = collections.deque(maxlen=20000)
        self.recent_latencies_ms: "collections.deque[float]" = collections.deque(maxlen=512)
        self._loop: Optional[asyncio.AbstractEventLoop] = None

    def _on_snapshot(self, head: HeadPair, snap_no: int, tx_ids: List[str], lat_ms: Optional[float], target_rooms: Optional[set] = None):
        n = len(tx_ids)
        if n > 0:
            now = time.monotonic()
            self.total_confirmed_txs += n
            for _ in range(n):
                self.recent_tx_times.append(now)
            cutoff_1s = now - 1.0
            tps_1s = sum(1 for ts in self.recent_tx_times if ts >= cutoff_1s)
            if tps_1s > self.peak_tps:
                self.peak_tps = float(tps_1s)
        if lat_ms is not None:
            self.recent_latencies_ms.append(lat_ms)
        if head.room_ids and self._loop is not None:
            evt = {
                "type": "snapshot_confirmed",
                "snapshot": snap_no,
                "tx_count": n,
                "latency_ms": lat_ms,
                "confirmed_total": self.total_confirmed_txs,
            }
            if tx_ids:
                evt["tx_id"] = tx_ids[0]
            recipients = (target_rooms & head.room_ids) if target_rooms else head.room_ids
            for rid in list(recipients):
                room = self.rooms.get(rid)
                if room is not None:
                    self._loop.create_task(room.broadcast(evt))

    def stats(self) -> dict:
        now = time.monotonic()
        cutoff_60 = now - 60.0
        cutoff_10 = now - 10.0
        cutoff_1 = now - 1.0
        while self.recent_tx_times and self.recent_tx_times[0] < cutoff_60:
            self.recent_tx_times.popleft()
        c10 = 0
        c1 = 0
        for ts in reversed(self.recent_tx_times):
            if ts >= cutoff_1:
                c1 += 1
            if ts >= cutoff_10:
                c10 += 1
            else:
                break
        if c1 > self.peak_tps:
            self.peak_tps = float(c1)
        live_tps_1s = round(float(c1), 3)
        live_tps_10s = round(c10 / 10.0, 3)
        live_tps = round(len(self.recent_tx_times) / 60.0, 3)
        med = round(statistics.median(self.recent_latencies_ms), 2) if self.recent_latencies_ms else None
        active_rooms = sum(1 for r in self.rooms.values() if r.is_full)
        waiting_rooms = sum(1 for r in self.rooms.values() if (not r.solo) and r.count == 1)
        solo_rooms = sum(1 for r in self.rooms.values() if r.solo)
        open_head_ids = sorted({
            hid for h in self.heads if h.is_open
            for hid in (h.a.head_id or h.b.head_id,) if hid
        })
        return {
            "active_heads": sum(1 for h in self.heads if h.is_active),
            "open_heads": sum(1 for h in self.heads if h.is_open),
            "open_head_ids": open_head_ids,
            "live_tps": live_tps,
            "live_tps_1s": live_tps_1s,
            "live_tps_10s": live_tps_10s,
            "peak_tps": round(self.peak_tps, 3),
            "total_confirmed_txs": self.total_confirmed_txs,
            "median_snapshot_ms": med,
            "rooms_active": active_rooms,
            "rooms_waiting": waiting_rooms,
            "rooms_solo": solo_rooms,
        }

    def _head_has_2p(self, head: HeadPair) -> bool:
        return any((not self.rooms[rid].solo) for rid in head.room_ids if rid in self.rooms)

    def _pick_solo_party_slot(self, head: HeadPair) -> int:
        c0 = 0
        c1 = 0
        for rid in head.room_ids:
            r = self.rooms.get(rid)
            if r is None:
                continue
            if r.solo:
                if r.party_slot == 0:
                    c0 += 1
                else:
                    c1 += 1
            else:
                c0 += 1
                c1 += 1
        if c0 != c1:
            return 0 if c0 < c1 else 1
        b0 = head.a._pick_party_utxo()
        b1 = head.b._pick_party_utxo()
        l0 = b0[2] if b0 else 0
        l1 = b1[2] if b1 else 0
        return 0 if l0 >= l1 else 1

    def _pick_free_head(self, allow_share: bool = False) -> Optional[HeadPair]:
        if allow_share:
            # Prefer open free heads first; if all heads are occupied, share an open head cleanly.
            if not self.heads:
                return None
            return min(
                self.heads,
                key=lambda h: (not h.is_open, len(h.room_ids) > 0, self._head_has_2p(h), not h.is_active, len(h.room_ids), h.idx),
            )
        # For 2P rooms, only pick a head without another 2P room; prefer completely free open heads.
        candidates = [h for h in self.heads if not self._head_has_2p(h)]
        if not candidates:
            return None
        candidates.sort(key=lambda h: (not h.is_open, len(h.room_ids) > 0, not h.is_active, len(h.room_ids), h.idx))
        return candidates[0]

    def _release_room(self, room: Room):
        if self.waiting_room_id == room.id:
            self.waiting_room_id = None
        room.head.room_ids.discard(room.id)
        self.rooms.pop(room.id, None)

    async def _reap_idle_loop(self):
        while True:
            await asyncio.sleep(15.0)
            now = time.monotonic()
            for room in list(self.rooms.values()):
                limit = ACTIVE_IDLE_SEC if (room.is_full or room.solo) else WAITING_IDLE_SEC
                if now - room.last_active > limit:
                    if not room.solo:
                        await room.broadcast({"type": "peer_left", "reason": "idle"})
                    for p in list(room.players):
                        if p is not None:
                            await p.close()
                    self._release_room(room)

    def _client_ip(self, headers: Dict[str, str], writer: asyncio.StreamWriter) -> str:
        cf_ip = headers.get("cf-connecting-ip", "").strip()
        if cf_ip and len(cf_ip) <= 64:
            return cf_ip
        peer = writer.get_extra_info("peername")
        return str(peer[0]) if peer else "unknown"

    def _http_reply(self, writer: asyncio.StreamWriter, status: str, body: bytes, ctype: str, origin: str = ""):
        hdrs = [
            f"HTTP/1.1 {status}",
            f"Content-Type: {ctype}",
            f"Content-Length: {len(body)}",
            "Cache-Control: no-store",
            "X-Content-Type-Options: nosniff",
            "Connection: close",
        ]
        if origin in ALLOWED_ORIGINS:
            hdrs.append(f"Access-Control-Allow-Origin: {origin}")
            hdrs.append("Vary: Origin")
        writer.write(("\r\n".join(hdrs) + "\r\n\r\n").encode("ascii") + body)

    async def handle_client(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        ip = "unknown"
        ws_counted = False
        conn: Optional[ClientConn] = None
        try:
            raw = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=10.0)
            if len(raw) > 8192:
                self._http_reply(writer, "431 Request Header Fields Too Large", b'{"error":"headers too large"}', "application/json")
                await writer.drain()
                return
            lines = raw.decode("latin1").split("\r\n")
            req_line = lines[0].split()
            if len(req_line) < 2:
                return
            method, target = req_line[0], req_line[1]
            headers: Dict[str, str] = {}
            for line in lines[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    headers[k.strip().lower()] = v.strip()
            ip = self._client_ip(headers, writer)
            origin = headers.get("origin", "")
            parsed = urllib.parse.urlsplit(target)
            path = parsed.path

            if method == "OPTIONS":
                self._http_reply(writer, "204 No Content", b"", "text/plain", origin)
                await writer.drain()
                return

            if path == "/health" and method == "GET":
                if not self.http_limiter.allow(ip):
                    self._http_reply(writer, "429 Too Many Requests", b'{"error":"rate limited"}', "application/json", origin)
                else:
                    self._http_reply(writer, "200 OK", b'{"ok":true}', "application/json", origin)
                await writer.drain()
                return

            if path == "/stats" and method == "GET":
                if not self.http_limiter.allow(ip):
                    self._http_reply(writer, "429 Too Many Requests", b'{"error":"rate limited"}', "application/json", origin)
                else:
                    body = json.dumps(self.stats(), separators=(",", ":")).encode("utf-8")
                    self._http_reply(writer, "200 OK", body, "application/json", origin)
                await writer.drain()
                return

            if path == "/play" and method == "GET" and headers.get("upgrade", "").lower() == "websocket":
                if origin not in ALLOWED_ORIGINS:
                    self._http_reply(writer, "403 Forbidden", b'{"error":"forbidden origin"}', "application/json")
                    await writer.drain()
                    return
                if self.ip_conns.get(ip, 0) >= MAX_CONNS_PER_IP:
                    self._http_reply(writer, "429 Too Many Requests", b'{"error":"too many connections"}', "application/json", origin)
                    await writer.drain()
                    return
                ws_key = headers.get("sec-websocket-key", "")
                if not ws_key or len(ws_key) > 128:
                    self._http_reply(writer, "400 Bad Request", b'{"error":"bad websocket key"}', "application/json", origin)
                    await writer.drain()
                    return
                accept = base64.b64encode(hashlib.sha1((ws_key + WS_GUID).encode("ascii")).digest()).decode("ascii")
                writer.write(
                    (
                        "HTTP/1.1 101 Switching Protocols\r\n"
                        "Upgrade: websocket\r\n"
                        "Connection: Upgrade\r\n"
                        f"Sec-WebSocket-Accept: {accept}\r\n"
                        "X-Content-Type-Options: nosniff\r\n\r\n"
                    ).encode("ascii")
                )
                await writer.drain()
                self.ip_conns[ip] = self.ip_conns.get(ip, 0) + 1
                ws_counted = True
                conn = ClientConn(reader, writer, ip)
                await self._run_player(conn, urllib.parse.parse_qs(parsed.query))
                return

            self._http_reply(writer, "404 Not Found", b'{"error":"not found"}', "application/json", origin)
            await writer.drain()
        except (asyncio.TimeoutError, asyncio.IncompleteReadError, ConnectionError, WsClosed):
            pass
        except WsTooBig:
            try:
                writer.write(_ws_frame(8, struct.pack("!H", 1009), mask=False))
                await writer.drain()
            except Exception:
                pass
        finally:
            if conn is not None and conn.room is not None:
                room = conn.room
                other = room.players[1 - conn.player]
                room.players[conn.player] = None
                if other is not None:
                    try:
                        await other.send_json({"type": "peer_left", "reason": "disconnected"})
                    except Exception:
                        pass
                if room.count == 0:
                    self._release_room(room)
                elif self.waiting_room_id is None:
                    # Keep solo room waiting until idle reap or peer joins.
                    pass
            if ws_counted:
                cur = self.ip_conns.get(ip, 1) - 1
                if cur <= 0:
                    self.ip_conns.pop(ip, None)
                else:
                    self.ip_conns[ip] = cur
            try:
                writer.close()
            except Exception:
                pass

    async def _assign_room(self, conn: ClientConn, query: Dict[str, List[str]]) -> Optional[Room]:
        is_solo = (query.get("mode") or [""])[0].strip().lower() == "solo"
        raw_room = (query.get("room") or [""])[0].strip()
        if raw_room:
            if not ROOM_CODE_RE.match(raw_room):
                await conn.send_json({"type": "error", "message": "invalid room"})
                return None
            req_room = raw_room.lower()
            existing = self.rooms.get(req_room)
            if existing is not None:
                if is_solo or existing.solo or existing.is_full:
                    await conn.send_json({"type": "error", "message": "room full"})
                    return None
                slot = 0 if existing.players[0] is None else 1
                existing.players[slot] = conn
                conn.player = slot
                conn.room = existing
                existing.last_active = time.monotonic()
                return existing
            head = self._pick_free_head(allow_share=is_solo)
            if head is None:
                await conn.send_json({"type": "error", "message": "no rooms available"})
                return None
            party_slot = self._pick_solo_party_slot(head) if is_solo else 0
            room = Room(req_room, head, solo=is_solo, party_slot=party_slot)
            head.room_ids.add(room.id)
            room.players[0] = conn
            conn.player = 0
            conn.room = room
            self.rooms[room.id] = room
            return room

        if is_solo:
            head = self._pick_free_head(allow_share=True)
            if head is None:
                await conn.send_json({"type": "error", "message": "no rooms available"})
                return None
            rid = "s-" + secrets.token_hex(4)
            while rid in self.rooms:
                rid = "s-" + secrets.token_hex(4)
            party_slot = self._pick_solo_party_slot(head)
            room = Room(rid, head, solo=True, party_slot=party_slot)
            head.room_ids.add(rid)
            room.players[0] = conn
            conn.player = 0
            conn.room = room
            self.rooms[rid] = room
            return room

        # Auto-matchmaking queue
        if self.waiting_room_id and self.waiting_room_id in self.rooms:
            room = self.rooms[self.waiting_room_id]
            if not room.solo and not room.is_full:
                slot = 0 if room.players[0] is None else 1
                room.players[slot] = conn
                conn.player = slot
                conn.room = room
                room.last_active = time.monotonic()
                self.waiting_room_id = None
                return room

        head = self._pick_free_head(allow_share=False)
        if head is None:
            await conn.send_json({"type": "error", "message": "no rooms available"})
            return None
        rid = secrets.token_hex(4)
        while rid in self.rooms:
            rid = secrets.token_hex(4)
        room = Room(rid, head, solo=False)
        head.room_ids.add(rid)
        room.players[0] = conn
        conn.player = 0
        conn.room = room
        self.rooms[rid] = room
        self.waiting_room_id = rid
        return room

    async def _run_player(self, conn: ClientConn, query: Dict[str, List[str]]):
        if (query.get("tx_mode") or [""])[0] == "per_frame":
            conn.tx_mode = "per_frame"
        q_net_mode = (query.get("net_mode") or [""])[0].strip().lower()
        if q_net_mode in VALID_NET_MODES:
            conn.net_mode = q_net_mode
        room = await self._assign_room(conn, query)
        if room is None:
            return
        if room.solo:
            await conn.send_json({
                "type": "matched",
                "room": room.id,
                "player": 0,
                "solo": True,
                "head_open": room.head.is_open,
                "tx_mode": conn.tx_mode,
                "net_mode": conn.net_mode,
                "peer_connected": False,
            })
        elif room.is_full:
            for idx, p in enumerate(room.players):
                if p is not None:
                    await p.send_json({
                        "type": "matched",
                        "room": room.id,
                        "player": idx,
                        "head_open": room.head.is_open,
                        "tx_mode": p.tx_mode,
                        "net_mode": p.net_mode,
                        "peer_connected": True,
                    })
        else:
            await conn.send_json({
                "type": "queued",
                "room": room.id,
                "player": conn.player,
                "tx_mode": conn.tx_mode,
                "net_mode": conn.net_mode,
            })

        while True:
            raw = await _ws_read_msg(conn.reader, conn.writer, MAX_FRAME_BYTES)
            if not conn.limiter.allow(conn.ip):
                await conn.send_json({"type": "error", "message": "rate limited"})
                continue
            try:
                msg = json.loads(raw)
            except Exception:
                continue
            if not isinstance(msg, dict):
                continue
            mtype = msg.get("type")
            now = time.monotonic()
            conn.last_active = now
            room.last_active = now
            if mtype == "ping":
                await conn.send_json({"type": "pong", "ts": msg.get("ts")})
                continue
            if mtype == "config":
                updated = False
                mode = msg.get("tx_mode")
                if mode in ("checkpoint", "per_frame"):
                    conn.tx_mode = mode
                    updated = True
                nm = msg.get("net_mode")
                if isinstance(nm, str) and nm.lower() in VALID_NET_MODES:
                    conn.net_mode = nm.lower()
                    updated = True
                if updated:
                    await conn.send_json({
                        "type": "config_ack",
                        "tx_mode": conn.tx_mode,
                        "net_mode": conn.net_mode,
                    })
                continue
            if mtype == "net_pkt":
                data = msg.get("data")
                seq = msg.get("seq", 0)
                if (
                    not isinstance(data, str)
                    or len(data) == 0
                    or len(data) > MAX_NET_PKT_CHARS
                    or not isinstance(seq, int)
                    or isinstance(seq, bool)
                    or seq < 0
                ):
                    await conn.send_json({"type": "error", "message": "invalid net_pkt"})
                    continue
                if not room.solo:
                    other = room.players[1 - conn.player]
                    if other is not None:
                        try:
                            await other.send_json({
                                "type": "net_pkt",
                                "from": conn.player,
                                "data": data,
                                "seq": seq,
                            })
                        except Exception:
                            pass
                continue
            if mtype == "match_ready":
                nm = msg.get("net_mode")
                if isinstance(nm, str) and nm.lower() in VALID_NET_MODES:
                    nm = nm.lower()
                else:
                    nm = conn.net_mode
                skill = msg.get("skill")
                if skill is not None and (not isinstance(skill, int) or isinstance(skill, bool) or skill < 0 or skill > 4):
                    await conn.send_json({"type": "error", "message": "invalid match_ready"})
                    continue
                mp = msg.get("map")
                if mp is not None:
                    if isinstance(mp, bool) or (not isinstance(mp, int) and not isinstance(mp, str)):
                        await conn.send_json({"type": "error", "message": "invalid match_ready"})
                        continue
                    if isinstance(mp, str) and len(mp) > 32:
                        await conn.send_json({"type": "error", "message": "invalid match_ready"})
                        continue
                if not room.solo:
                    other = room.players[1 - conn.player]
                    if other is not None:
                        try:
                            await other.send_json({
                                "type": "match_ready",
                                "from": conn.player,
                                "net_mode": nm,
                                "skill": skill,
                                "map": mp,
                            })
                        except Exception:
                            pass
                continue
            if mtype == "register_session":
                pubkey_hex = msg.get("pubkey_hex")
                if not isinstance(pubkey_hex, str) or len(pubkey_hex) != 64 or not _is_hex(pubkey_hex):
                    await conn.send_json({"type": "error", "message": "invalid pubkey_hex"})
                    continue
                if not self.session_fund_limiter.allow(conn.ip):
                    await conn.send_json({"type": "error", "message": "session funding rate limited"})
                    continue
                pkh = hashlib.blake2b(bytes.fromhex(pubkey_hex), digest_size=28).digest()
                dest_addr_bytes = b"\x60" + pkh  # Preview/testnet enterprise key address
                funded, err = await room.party_for(conn.player).fund_session(dest_addr_bytes, room_id=room.id)
                if err is not None:
                    await conn.send_json({"type": "error", "message": err})
                else:
                    await conn.send_json(funded)
                continue
            if mtype == "signed_tx":
                gametic = msg.get("gametic")
                mem_hash = str(msg.get("mem_hash") or "")[:64]
                cmd = msg.get("cmd")
                cbor_hex = msg.get("cbor_hex")
                if not isinstance(gametic, int) or gametic < 0 or gametic > 10_000_000:
                    await conn.send_json({"type": "error", "message": "invalid gametic"})
                    continue
                if (
                    not isinstance(cbor_hex, str)
                    or len(cbor_hex) == 0
                    or len(cbor_hex) > MAX_SIGNED_TX_HEX_CHARS
                    or not _is_hex(cbor_hex)
                ):
                    await conn.send_json({"type": "error", "message": "invalid cbor_hex"})
                    continue
                try:
                    tx_hash = extract_conway_tx_hash(bytes.fromhex(cbor_hex))
                except Exception:
                    await conn.send_json({"type": "error", "message": "malformed transaction cbor"})
                    continue
                other = room.players[1 - conn.player] if not room.solo else None
                if other is not None:
                    try:
                        await other.send_json({
                            "type": "peer_input",
                            "player": conn.player,
                            "gametic": gametic,
                            "cmd": cmd,
                            "mem_hash": mem_hash,
                        })
                    except Exception:
                        pass
                if await room.party_for(conn.player).forward_signed_tx(tx_hash, cbor_hex.lower(), room_id=room.id):
                    await conn.send_json({
                        "type": "l2_submitted",
                        "gametic": gametic,
                        "tx_id": tx_hash,
                    })
                else:
                    await conn.send_json({"type": "error", "message": "head unavailable"})
                continue
            if mtype in ("tic", "checkpoint"):
                gametic = msg.get("gametic")
                mem_hash = str(msg.get("mem_hash") or "")[:64]
                cmd = msg.get("cmd")
                if not isinstance(gametic, int) or gametic < 0 or gametic > 10_000_000:
                    continue
                other = room.players[1 - conn.player] if not room.solo else None
                if other is not None:
                    try:
                        await other.send_json({
                            "type": "peer_input",
                            "player": conn.player,
                            "gametic": gametic,
                            "cmd": cmd,
                            "mem_hash": mem_hash,
                        })
                    except Exception:
                        pass
                # Submit a real zero-fee L2 NewTx carrying TicCmd/gametic/mem_hash on checkpoints,
                # in 35 Hz per_frame stress mode, or when commit_l2=true.
                should_submit = (
                    mtype == "checkpoint"
                    or conn.tx_mode == "per_frame"
                    or msg.get("commit_l2") is True
                )
                if should_submit:
                    meta = {
                        "g": gametic,
                        "h": mem_hash,
                        "p": conn.player,
                        "c": json.dumps(cmd, separators=(",", ":"))[:60] if cmd is not None else "",
                    }
                    tx_hash = await room.party_for(conn.player).submit_l2_checkpoint(meta, room_id=room.id)
                    if tx_hash:
                        await conn.send_json({
                            "type": "l2_submitted",
                            "gametic": gametic,
                            "tx_id": tx_hash,
                        })

    async def start(self):
        self._loop = asyncio.get_running_loop()
        for h in self.heads:
            asyncio.create_task(h.a.run_forever())
            asyncio.create_task(h.b.run_forever())
        asyncio.create_task(self._reap_idle_loop())
        server = await asyncio.start_server(self.handle_client, LISTEN_HOST, LISTEN_PORT, limit=MAX_FRAME_BYTES)
        async with server:
            await server.serve_forever()


if __name__ == "__main__":
    asyncio.run(RelayServer().start())
