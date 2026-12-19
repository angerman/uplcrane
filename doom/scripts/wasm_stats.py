#!/usr/bin/env python3
"""Print doom_guest.wasm stats for Wave 2 (wasm2uplc subset planning):
file size, function count, memory pages, data segments (+static end),
and the unique opcode bytes / mnemonics (via llvm-objdump when present).
Usage: wasm_stats.py PATH.wasm [more.wasm ...]"""
import glob, os, shutil, subprocess, sys

def uleb(b, i):
    r = 0; s = 0
    while True:
        x = b[i]; i += 1
        r |= (x & 0x7F) << s; s += 7
        if not x & 0x80: return r, i

def sleb(b, i):
    r = 0; s = 0
    while True:
        x = b[i]; i += 1
        r |= (x & 0x7F) << s; s += 7
        if not x & 0x80:
            if x & 0x40: r -= 1 << s
            return r, i

def vec_len(b, i):
    n, i = uleb(b, i); return n, i

def stats(path):
    b = open(path, "rb").read()
    assert b[:4] == b"\x00asm", path
    i = 8
    funcs_decl = funcs_import = 0
    memories = []
    data_segs = 0; data_end = 0; data_bytes = 0
    exports = []
    while i < len(b):
        sid = b[i]; i += 1
        size, i = uleb(b, i)
        body = b[i:i + size]
        if sid == 2:  # import
            n, j = vec_len(body, 0)
            for _ in range(n):
                ln, j = uleb(body, j); j += ln
                ln, j = uleb(body, j); j += ln
                kind = body[j]; j += 1
                if kind == 0: funcs_import += 1; _, j = uleb(body, j)
                elif kind == 1:  # table
                    j += 1; _, j = uleb(body, j + 1) if body[j] & 1 else (0, j + 1)
                elif kind == 2:  # memory
                    flags = body[j]; j += 1
                    _, j = uleb(body, j)
                    if flags & 1: _, j = uleb(body, j)
                elif kind == 3: j += 2  # global: valtype + mut
        elif sid == 3:  # function
            funcs_decl, _ = vec_len(body, 0)
        elif sid == 5:  # memory
            n, j = vec_len(body, 0)
            for _ in range(n):
                flags = body[j]; j += 1
                lo, j = uleb(body, j)
                hi = None
                if flags & 1: hi, j = uleb(body, j)
                memories.append((lo, hi))
        elif sid == 7:  # export
            n, j = vec_len(body, 0)
            for _ in range(n):
                ln, j = uleb(body, j)
                name = body[j:j + ln].decode("utf8", "replace"); j += ln
                j += 1  # kind
                _, j = uleb(body, j)
                exports.append(name)
        elif sid == 11:  # data
            n, j = vec_len(body, 0); data_segs = n
            for _ in range(n):
                flags, j = uleb(body, j)
                off = 0
                if flags in (0, 2):
                    if flags == 2: _, j = uleb(body, j)
                    assert body[j] == 0x41, body[j]  # i32.const
                    off, j = sleb(body, j + 1)
                    assert body[j] == 0x0B; j += 1
                ln, j = uleb(body, j)
                data_bytes += ln; data_end = max(data_end, off + ln); j += ln
        i += size
    print(f"== {path}")
    print(f"file_size={len(b)}")
    print(f"functions_declared={funcs_decl} functions_imported={funcs_import} total={funcs_decl + funcs_import}")
    for lo, hi in memories:
        print(f"memory_min_pages={lo} memory_max_pages={hi} page_bytes=65536 initial_bytes={lo * 65536}")
    print(f"data_segments={data_segs} data_bytes={data_bytes} static_end={data_end} (0x{data_end:x})")
    print(f"exports={exports}")
    objdump = os.environ.get("LLVM_OBJDUMP") or shutil.which("llvm-objdump")
    if not objdump:
        for cand in sorted(glob.glob("/nix/store/*emscripten-llvm*/bin/llvm-objdump") +
                           glob.glob("/nix/store/*llvm*/bin/llvm-objdump")):
            if os.access(cand, os.X_OK): objdump = cand; break
    if objdump:
        out = subprocess.run([objdump, "-d", path], capture_output=True, text=True).stdout
        ops, mnems = [], set()
        import re
        for m in re.finditer(r"^\s*[0-9a-f]+:\s+((?:[0-9a-f]{2}\s+)+)\t(\S+)", out, re.M):
            hexbytes = m.group(1).split()
            mnem = m.group(2)
            if hexbytes:
                ops.append(" ".join(hexbytes[:2]) if hexbytes[0] in ("fc", "fd", "fb") and len(hexbytes) > 1 else hexbytes[0])
            if mnem[0].isalpha() and ":" not in mnem:
                mnems.add(mnem)
        uniq = sorted(set(ops))
        print(f"unique_opcodes={len(uniq)}: {' '.join(uniq)}")
        print(f"unique_mnemonics={len(mnems)}: {' '.join(sorted(mnems))}")
    else:
        print("unique_opcodes=UNAVAILABLE (llvm-objdump not found; set LLVM_OBJDUMP)")

for p in sys.argv[1:]:
    stats(p)
