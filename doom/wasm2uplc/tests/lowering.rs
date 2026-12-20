//! End-to-end `wasm2uplc` tests: hand-assembled wasm modules lowered to
//! UPLC `.flat`, decoded, lazy-JIT compiled, and executed through the
//! `Constr 0 [init_fn, tick_fn, fb_info_fn]` stepping protocol.

use std::time::Instant;

use uplcrane::ir::FuncKind;
use uplcrane::runtime::{RuntimeCtx, VAL_UNIT, encode_fixnum};
use uplcrane::{
    ExBudget, JitConfig, JitEngine, OptLevel, lower_program,
};
use wasm2uplc::compile::{LowerConfig, lower_module};
use wasm2uplc::module::parse_module;

// ---------- tiny wasm builder ----------

fn leb_u(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
    out
}

fn leb_s(mut v: i64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        let sign = b & 0x40 != 0;
        if (v == 0 && !sign) || (v == -1 && sign) {
            out.push(b);
            break;
        }
        b |= 0x80;
        out.push(b);
    }
    out
}

fn section(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![id];
    v.extend(leb_u(payload.len() as u64));
    v.extend(payload);
    v
}

fn vec_of(items: &[Vec<u8>]) -> Vec<u8> {
    let mut v = leb_u(items.len() as u64);
    for it in items {
        v.extend(it);
    }
    v
}

fn i32c(v: i32) -> Vec<u8> {
    let mut v8 = vec![0x41];
    v8.extend(leb_s(v as i64));
    v8
}
fn i64c(v: i64) -> Vec<u8> {
    let mut v8 = vec![0x42];
    v8.extend(leb_s(v));
    v8
}
fn f64c(f: f64) -> Vec<u8> {
    let mut v8 = vec![0x44];
    v8.extend(f.to_bits().to_le_bytes());
    v8
}
const I32: u8 = 0x7f;

#[derive(Default)]
struct Builder {
    types: Vec<(Vec<u8>, Vec<u8>)>,
    funcs: Vec<(u32, Vec<u8>, Vec<u8>)>, // typeidx, locals-valtypes, body (no final end)
    mem_pages: u64,
    exports: Vec<(String, u8, u32)>,
    globals: Vec<(u8, bool, Vec<u8>)>, // type, mutable, init expr (no end)
    table_min: Option<u32>,
    elems: Vec<(u32, Vec<u32>)>, // offset, funcs (active table 0)
    datas: Vec<(u32, Vec<u8>)>,  // offset, bytes (active memory 0)
}

impl Builder {
    fn new() -> Self {
        Self {
            mem_pages: 1,
            ..Default::default()
        }
    }
    fn ty(&mut self, params: &[u8], results: &[u8]) -> u32 {
        let key = (params.to_vec(), results.to_vec());
        if let Some(i) = self.types.iter().position(|t| *t == key) {
            return i as u32;
        }
        self.types.push(key);
        (self.types.len() - 1) as u32
    }
    fn func(&mut self, ty: u32, locals: &[u8], body: &[u8]) -> u32 {
        self.funcs.push((ty, locals.to_vec(), body.to_vec()));
        (self.funcs.len() - 1) as u32
    }
    fn build(&self) -> Vec<u8> {
        let mut out = b"\0asm\x01\0\0\0".to_vec();
        if !self.types.is_empty() {
            let items: Vec<Vec<u8>> = self
                .types
                .iter()
                .map(|(p, r)| {
                    let mut v = vec![0x60];
                    v.extend(leb_u(p.len() as u64));
                    v.extend(p);
                    v.extend(leb_u(r.len() as u64));
                    v.extend(r);
                    v
                })
                .collect();
            out.extend(section(1, &vec_of(&items)));
        }
        if !self.funcs.is_empty() {
            let items: Vec<Vec<u8>> = self
                .funcs
                .iter()
                .map(|(t, _, _)| leb_u(*t as u64))
                .collect();
            out.extend(section(3, &vec_of(&items)));
        }
        if let Some(min) = self.table_min {
            let mut item = vec![0x70, 0x00];
            item.extend(leb_u(min as u64));
            out.extend(section(4, &vec_of(&[item])));
        }
        {
            let mut item = vec![0x00];
            item.extend(leb_u(self.mem_pages));
            out.extend(section(5, &vec_of(&[item])));
        }
        if !self.globals.is_empty() {
            let items: Vec<Vec<u8>> = self
                .globals
                .iter()
                .map(|(t, m, init)| {
                    let mut v = vec![*t, *m as u8];
                    v.extend(init);
                    v.push(0x0b);
                    v
                })
                .collect();
            out.extend(section(6, &vec_of(&items)));
        }
        if !self.exports.is_empty() {
            let items: Vec<Vec<u8>> = self
                .exports
                .iter()
                .map(|(n, k, i)| {
                    let mut v = leb_u(n.len() as u64);
                    v.extend(n.as_bytes());
                    v.push(*k);
                    v.extend(leb_u(*i as u64));
                    v
                })
                .collect();
            out.extend(section(7, &vec_of(&items)));
        }
        if !self.elems.is_empty() {
            let items: Vec<Vec<u8>> = self
                .elems
                .iter()
                .map(|(off, funcs)| {
                    let mut v = vec![0x00];
                    v.extend(i32c(*off as i32));
                    v.push(0x0b);
                    v.extend(leb_u(funcs.len() as u64));
                    for f in funcs {
                        v.extend(leb_u(*f as u64));
                    }
                    v
                })
                .collect();
            out.extend(section(9, &vec_of(&items)));
        }
        if !self.funcs.is_empty() {
            let items: Vec<Vec<u8>> = self
                .funcs
                .iter()
                .map(|(_, locals, body)| {
                    let mut inner = leb_u(locals.len() as u64);
                    for l in locals {
                        inner.extend(leb_u(1));
                        inner.push(*l);
                    }
                    inner.extend(body);
                    inner.push(0x0b);
                    let mut v = leb_u(inner.len() as u64);
                    v.extend(inner);
                    v
                })
                .collect();
            out.extend(section(10, &vec_of(&items)));
        }
        if !self.datas.is_empty() {
            let items: Vec<Vec<u8>> = self
                .datas
                .iter()
                .map(|(off, data)| {
                    let mut v = vec![0x00];
                    v.extend(i32c(*off as i32));
                    v.push(0x0b);
                    v.extend(leb_u(data.len() as u64));
                    v.extend(data);
                    v
                })
                .collect();
            out.extend(section(11, &vec_of(&items)));
        }
        out
    }
}

// ---------- execution harness ----------

struct Harness {
    lazy: uplcrane::LazyCompiledProgram,
    ctx: RuntimeCtx,
    init_fn: u64,
    tick_fn: u64,
    // Part of the stepping protocol; retained for completeness.
    #[allow(dead_code)]
    fb_info_fn: u64,
}

fn harness(wasm: &[u8], mem_bytes: usize) -> Harness {
    let m = parse_module(wasm).expect("parse");
    let cfg = LowerConfig {
        mem_bytes: Some(mem_bytes),
    };
    let prog = lower_module(&m, &cfg).expect("lower");
    let flat = uplcrane::encode_program(&prog);
    let decoded = uplcrane::decode_program(&flat).expect("decode");
    let ir = lower_program(&decoded).expect("ir");
    let mut lazy = JitEngine::new()
        .expect("engine")
        .compile_lazy(
            ir,
            JitConfig {
                track_budget: false,
                capture_clif: false,
                opt_level: OptLevel::Speed,
            },
        )
        .expect("lazy");
    let mut ctx = lazy.new_ctx(ExBudget::unlimited());
    ctx.resize_linear_mem(mem_bytes);
    let root = lazy.execute_val_in_ctx(&mut ctx).expect("entry");
    let (tag, fields) = ctx.raw_constr_fields(root).expect("root Constr 0");
    assert_eq!(tag, 0);
    assert_eq!(fields.len(), 3);
    let init_fn = fields[0];
    let tick_fn = fields[1];
    let fb_info_fn = fields[2];
    Harness {
        lazy,
        ctx,
        init_fn,
        tick_fn,
        fb_info_fn,
    }
}

impl Harness {
    fn init(&mut self, wad_ptr: i64, wad_len: i64) {
        let arg = self
            .ctx
            .alloc_constr(0, &[encode_fixnum(wad_ptr), encode_fixnum(wad_len)]);
        self.lazy.call_closure_in_ctx(self.init_fn, arg, &mut self.ctx)
            .expect("init_fn");
    }
    fn tick(&mut self, arg: i64) -> i64 {
        let out = self
            .lazy
            .call_closure_in_ctx(self.tick_fn, encode_fixnum(arg), &mut self.ctx)
            .expect("tick_fn");
        (out as i64) >> 1
    }
}

/// Standard guest-shaped module: tick(i32)->i32 from `body`, plus
/// init/fb_ptr/gametic stubs. `locals` are declared locals after arg0.
fn tick_module(body: &[u8], locals: &[u8]) -> Vec<u8> {
    tick_module_full(body, locals, &[], None)
}

fn tick_module_full(
    body: &[u8],
    locals: &[u8],
    extra_globals: &[(bool, Vec<u8>)],
    datas: Option<Vec<(u32, Vec<u8>)>>,
) -> Vec<u8> {
    let mut b = Builder::new();
    let t_tick = b.ty(&[I32], &[I32]);
    let t_init = b.ty(&[I32, I32], &[]);
    let t_fb = b.ty(&[], &[I32]);
    let _ = t_fb;
    for (mutable, init) in extra_globals {
        b.globals.push((I32, *mutable, init.clone()));
    }
    if let Some(ds) = &datas {
        for (off, data) in ds {
            b.datas.push((*off, data.clone()));
        }
    }
    let f_tick = b.func(t_tick, locals, body);
    let f_init = b.func(t_init, &[], &[]);
    let t0 = b.ty(&[], &[I32]);
    let f_fb = b.func(t0, &[], &i32c(65536));
    let f_gt = b.func(t0, &[], &i32c(7));
    b.exports.push(("memory".into(), 2, 0));
    b.exports.push(("doom_guest_init".into(), 0, f_init));
    b.exports.push(("doom_guest_tick".into(), 0, f_tick));
    b.exports.push(("doom_guest_fb_ptr".into(), 0, f_fb));
    b.exports.push(("doom_guest_gametic".into(), 0, f_gt));
    b.build()
}

fn eval_tick(body: &[u8], locals: &[u8], arg: i64) -> i64 {
    let wasm = tick_module(body, locals);
    let mut h = harness(&wasm, 65536);
    h.init(0, 0);
    h.tick(arg)
}

// ---------- opcode byte helpers ----------

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.iter().flat_map(|p| p.iter().copied()).collect()
}
fn memarg(offset: u32) -> Vec<u8> {
    let mut v = leb_u(0); // align 2^0
    v.extend(leb_u(offset as u64));
    v
}
fn load32(offset: u32) -> Vec<u8> {
    let mut v = vec![0x28];
    v.extend(memarg(offset));
    v
}
fn load8s(offset: u32) -> Vec<u8> {
    let mut v = vec![0x2c];
    v.extend(memarg(offset));
    v
}
fn load8u(offset: u32) -> Vec<u8> {
    let mut v = vec![0x2d];
    v.extend(memarg(offset));
    v
}
fn load16s(offset: u32) -> Vec<u8> {
    let mut v = vec![0x2e];
    v.extend(memarg(offset));
    v
}
fn load16u(offset: u32) -> Vec<u8> {
    let mut v = vec![0x2f];
    v.extend(memarg(offset));
    v
}
fn store32(offset: u32) -> Vec<u8> {
    let mut v = vec![0x36];
    v.extend(memarg(offset));
    v
}
fn store8(offset: u32) -> Vec<u8> {
    let mut v = vec![0x3a];
    v.extend(memarg(offset));
    v
}
fn store16(offset: u32) -> Vec<u8> {
    let mut v = vec![0x3b];
    v.extend(memarg(offset));
    v
}

#[test]
fn i32_arithmetic_and_unary() {
    // tick(x) = x*3 + 7 - (x>>1)   (shr_s)
    let body = cat(&[
        &[0x20, 0x00],
        &i32c(3),
        &[0x6c], // i32.mul
        &i32c(7),
        &[0x6a], // i32.add
        &[0x20, 0x00],
        &i32c(1),
        &[0x77 - 0x02], // i32.shr_s is 0x75
        &[0x6b],         // i32.sub
    ]);
    // fix shr_s opcode: 0x75 (the expr above writes 0x75 via 0x77-2)
    assert_eq!(eval_tick(&body, &[], 10), 10 * 3 + 7 - 5);
    assert_eq!(eval_tick(&body, &[], -8), -24 + 7 - (-4));
    // clz/ctz/popcnt
    let b = cat(&[&i32c(0x0f0f), &[0x69]]); // popcnt(3855)=8
    assert_eq!(eval_tick(&b, &[], 0), 8);
    let b = cat(&[&i32c(16), &[0x67]]); // clz(16)=27
    assert_eq!(eval_tick(&b, &[], 0), 27);
    let b = cat(&[&i32c(0), &[0x68]]); // ctz(0)=32
    assert_eq!(eval_tick(&b, &[], 0), 32);
    // extend8_s / extend16_s
    let b = cat(&[&i32c(0x1ff), &[0xc0]]);
    assert_eq!(eval_tick(&b, &[], 0), -1);
    let b = cat(&[&i32c(0x1ffff), &[0xc1]]);
    assert_eq!(eval_tick(&b, &[], 0), -1);
    // rotl/rotr
    let b = cat(&[&i32c(0x12345678_u32 as i32), &i32c(8), &[0x77]]);
    assert_eq!(eval_tick(&b, &[], 0), 0x34567812_u32 as i32 as i64);
    let b = cat(&[&i32c(0x12345678_u32 as i32), &i32c(8), &[0x78]]);
    assert_eq!(eval_tick(&b, &[], 0), 0x78123456_u32 as i32 as i64);
}

#[test]
fn i32_unsigned_div_rem_shift_compare() {
    // div_u: -7 /u 2
    let b = cat(&[&i32c(-7), &i32c(2), &[0x6e]]);
    assert_eq!(eval_tick(&b, &[], 0), ((-7i32 as u32) / 2) as i32 as i64);
    // rem_u: -7 %u 3
    let b = cat(&[&i32c(-7), &i32c(3), &[0x70]]);
    assert_eq!(eval_tick(&b, &[], 0), ((-7i32 as u32) % 3) as i32 as i64);
    // div_s / rem_s truncation toward zero
    let b = cat(&[&i32c(-7), &i32c(2), &[0x6d]]);
    assert_eq!(eval_tick(&b, &[], 0), -3);
    let b = cat(&[&i32c(-7), &i32c(2), &[0x6f]]);
    assert_eq!(eval_tick(&b, &[], 0), -1);
    // shr_u of negative
    let b = cat(&[&i32c(-8), &i32c(2), &[0x76]]);
    assert_eq!(eval_tick(&b, &[], 0), ((-8i32 as u32) >> 2) as i32 as i64);
    // shl count masking (&31)
    let b = cat(&[&i32c(1), &i32c(33), &[0x74]]);
    assert_eq!(eval_tick(&b, &[], 0), 2);
    // lt_u: (-1 <u 1) = 0 ; gt_u = 1 ; le_u/ge_u
    let b = cat(&[&i32c(-1), &i32c(1), &[0x49]]);
    assert_eq!(eval_tick(&b, &[], 0), 0);
    let b = cat(&[&i32c(-1), &i32c(1), &[0x4b]]);
    assert_eq!(eval_tick(&b, &[], 0), 1);
    let b = cat(&[&i32c(-1), &i32c(1), &[0x4d]]);
    assert_eq!(eval_tick(&b, &[], 0), 0);
    let b = cat(&[&i32c(-1), &i32c(1), &[0x4f]]);
    assert_eq!(eval_tick(&b, &[], 0), 1);
    // eqz / eq / ne
    let b = cat(&[&i32c(0), &[0x45]]);
    assert_eq!(eval_tick(&b, &[], 0), 1);
    let b = cat(&[&i32c(5), &i32c(5), &[0x46]]);
    assert_eq!(eval_tick(&b, &[], 0), 1);
    let b = cat(&[&i32c(5), &i32c(6), &[0x47]]);
    assert_eq!(eval_tick(&b, &[], 0), 1);
}

#[test]
fn memory_unaligned_and_offset() {
    // store i32 0x11223344 at 100, load unaligned at 100+1 via offset,
    // also load8_s of 0x80 byte, load16_u.
    let body = cat(&[
        &i32c(100),
        &i32c(0x11223344),
        &store32(0),
        &i32c(100),
        &load32(1), // bytes 01 02 03 00 -> 0x00332211
        &i32c(200),
        &i32c(-128),
        &store8(0),
        &i32c(200),
        &load8s(0),
        &[0x6a], // add (load32 value + load8s)... stack: [v32, v8s] add
        &i32c(300),
        &i32c(-1),
        &store16(0),
        &i32c(300),
        &load16u(0),
        &[0x6a],
    ]);
    // v = 0x00112233 + (-128) + 0xffff
    let expect = 0x00112233i64 - 128 + 0xffff;
    assert_eq!(eval_tick(&body, &[], 0), expect);
    // load8_u / load16_s sign checks
    let b = cat(&[&i32c(200), &i32c(-1), &store8(0), &i32c(200), &load8u(0)]);
    assert_eq!(eval_tick(&b, &[], 0), 255);
    let b = cat(&[&i32c(300), &i32c(-2), &store16(0), &i32c(300), &load16s(0)]);
    assert_eq!(eval_tick(&b, &[], 0), -2);
}

#[test]
fn memory_copy_fill_and_data_segment() {
    // data segment at 64: "ABCD"; tick copies 4 bytes 64->128, fills 1 byte at 200 with 9, returns load32(128)+load8_u(200)
    let wasm = tick_module_full(
        &cat(&[
            &i32c(128),
            &i32c(64),
            &i32c(4),
            &[0xfc, 0x0a, 0x00, 0x00], // memory.copy
            &i32c(200),
            &i32c(9),
            &i32c(1),
            &[0xfc, 0x0b, 0x00], // memory.fill
            &i32c(128),
            &load32(0),
            &i32c(200),
            &load8u(0),
            &[0x6a],
        ]),
        &[],
        &[],
        Some(vec![(64, b"ABCD".to_vec())]),
    );
    let mut h = harness(&wasm, 65536);
    h.init(0, 0);
    let expect = i32::from_le_bytes(*b"ABCD") as i64 + 9;
    assert_eq!(h.tick(0), expect);
    assert_eq!(&h.ctx.linear_mem()[128..132], b"ABCD");
}

#[test]
fn shadow_stack_does_not_overwrite_low_memory() {
    // Regression: the shadow SP must be seeded near the top of memory.
    // With a zero seed, tick's frame slots (param at offset 0) overwrite
    // the data segment at address 0 before the body runs.
    let wasm = tick_module_full(
        &cat(&[&i32c(0), &load8u(0)]),
        &[],
        &[],
        Some(vec![(0, b"ABCD".to_vec())]),
    );
    let mut h = harness(&wasm, 65536);
    h.init(0, 0);
    assert_eq!(h.tick(0x51), b'A' as i64);
}

#[test]
fn i64_ops_via_wrap() {
    // wrap_i64(i64.mul(0x100000001, 0x100000001)) low32 == 1
    let b = cat(&[&i64c(0x100000001), &i64c(0x100000001), &[0x7e], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), 1);
    // i64.div_s: -7 / 2 = -3 ; wrap
    let b = cat(&[&i64c(-7), &i64c(2), &[0x7f], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), -3);
    // i64.shr_u: (-8 as u64) >> 2 low32
    let b = cat(&[&i64c(-8), &i64c(2), &[0x88], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), (((-8i64) as u64) >> 2) as u32 as i32 as i64);
    // i64.shr_s: -8 >> 2 = -2
    let b = cat(&[&i64c(-8), &i64c(2), &[0x87], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), -2);
    // i64.shl with count masking: 1 << 65 -> 1 << 1
    let b = cat(&[&i64c(1), &i64c(65), &[0x86], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), 2);
    // i64.and/or/xor via bytestring route (low32 results)
    let b = cat(&[&i64c(0x0ff0), &i64c(0x00ff), &[0x83], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), 0x00f0);
    let b = cat(&[&i64c(0x0f00), &i64c(0x00ff), &[0x84], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), 0x0fff);
    let b = cat(&[&i64c(0x0ff0), &i64c(0x00ff), &[0x85], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), 0x0f0f);
    // negative i64 and: -1 & -1 -> -1 wrap -> -1... use extend trick: (x>>32) via shr_s then wrap
    let b = cat(&[&i64c(-1), &i64c(-1), &[0x83], &i64c(32), &[0x87], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), -1);
    // extend_i32_u(-1) = 0xffffffff -> wrap = -1
    let b = cat(&[&i32c(-1), &[0xad], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), -1);
    // extend_i32_s(-5) = -5
    let b = cat(&[&i32c(-5), &[0xac], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), -5);
    // i64.extend32_s(0x1ffffffff) -> -1
    let b = cat(&[&i64c(0x1ffffffff), &[0xc4], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), -1);
    // i64 popcnt/clz/ctz
    let b = cat(&[&i64c(0xff), &[0x7b], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), 8);
    let b = cat(&[&i64c(16), &[0x79], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), 59);
    let b = cat(&[&i64c(0x1000), &[0x7a], &[0xa7]]);
    assert_eq!(eval_tick(&b, &[], 0), 12);
    // i64 store/load round trip (i64.store=0x37, i64.load=0x29, wrap=0xa7)
    let b = cat(&[
        &i32c(512),
        &i64c(-1234567890123),
        &[0x37],
        &leb_u(0),
        &leb_u(0),
        &i32c(512),
        &[0x29],
        &leb_u(0),
        &leb_u(0),
        &[0xa7],
    ]);
    assert_eq!(eval_tick(&b, &[], 0), (-1234567890123i64) as i32 as i64);
}

#[test]
fn control_flow_block_loop_if_br_table() {
    // sum 1..=n with block+loop+br_if, locals: [acc(i32), i(i32)] locals idx1, idx2 (arg idx0)
    // tick(n): acc=0; i=1; block { loop { acc+=i; i+=1; br_if 1 (i>n); br 0 } } return acc
    let body = cat(&[
        &[0x02, 0x40], // block
        &[0x03, 0x40], // loop
        &[0x20, 0x01],
        &[0x20, 0x02],
        &[0x6a],
        &[0x21, 0x01], // local.set acc
        &[0x20, 0x02],
        &i32c(1),
        &[0x6a],
        &[0x21, 0x02], // local.set i
        &[0x20, 0x02],
        &[0x20, 0x00],
        &[0x4a], // i32.gt_s
        &[0x0d, 0x01], // br_if block
        &[0x0c, 0x00], // br loop
        &[0x0b], // end loop
        &[0x0b], // end block
        &[0x20, 0x01],
    ]);
    // need acc=0,i=1 init: prepend sets
    let body = cat(&[
        &i32c(0),
        &[0x21, 0x01],
        &i32c(1),
        &[0x21, 0x02],
        &body,
    ]);
    assert_eq!(eval_tick(&body, &[I32, I32], 10), 55);
    assert_eq!(eval_tick(&body, &[I32, I32], 100), 5050);
    assert_eq!(eval_tick(&body, &[I32, I32], 0), 1); // acc=1 after first iteration

    // if/else: tick(x) = if x==0 {111} else {222}
    let b = cat(&[
        &[0x20, 0x00],
        &[0x45], // eqz
        &[0x04, 0x7f], // if (result i32)
        &i32c(111),
        &[0x05],
        &i32c(222),
        &[0x0b],
    ]);
    assert_eq!(eval_tick(&b, &[], 0), 111);
    assert_eq!(eval_tick(&b, &[], 9), 222);

    // br_table: 0 -> $b (30), 1 -> $c (20), else -> $d (10), via locals.
    let b = cat(&[
        &i32c(0),
        &[0x21, 0x01], // local = 0
        &[0x02, 0x40], // $d
        &[0x02, 0x40], // $c
        &[0x02, 0x40], // $b
        &[0x20, 0x00],
        &[0x0e, 0x02, 0x00, 0x01, 0x02], // br_table [0, 1] default 2
        &[0x0b], // end $b
        &i32c(30),
        &[0x21, 0x01],
        &[0x20, 0x01],
        &[0x0f], // return
        &[0x0b], // end $c
        &i32c(20),
        &[0x21, 0x01],
        &[0x20, 0x01],
        &[0x0f], // return
        &[0x0b], // end $d
        &i32c(10),
        &[0x21, 0x01],
        &[0x20, 0x01],
    ]);
    assert_eq!(eval_tick(&b, &[I32], 0), 30);
    assert_eq!(eval_tick(&b, &[I32], 1), 20);
    assert_eq!(eval_tick(&b, &[I32], 2), 10);
    assert_eq!(eval_tick(&b, &[I32], 99), 10);
}

#[test]
fn calls_recursion_and_call_indirect() {
    // overwrite tick body to also exercise call_indirect: rebuild module with tick2
    let mut b2 = Builder::new();
    let t_ii = b2.ty(&[I32], &[I32]);
    let t_init = b2.ty(&[I32, I32], &[]);
    let t_0i = b2.ty(&[], &[I32]);
    let t_ind = b2.ty(&[I32], &[I32]);
    // tick(x): fib(x) + indirect[ x&1 ](10)
    let tick_body = cat(&[
        &[0x20, 0x00],
        &[0x10, 0x02], // call fib (index 2 below after ordering?) -- ordering fixed below
        &i32c(10),
        &[0x20, 0x00],
        &i32c(1),
        &[0x71], // and
        &[0x11],
        &leb_u(t_ind as u64),
        &leb_u(0),
        &[0x6a],
    ]);
    // order: 0 double, 1 inc, 2 fib, 3 tick, 4 init, 5 fb, 6 gametic
    let f_double = b2.func(t_ii, &[], &cat(&[&[0x20, 0x00], &i32c(2), &[0x6c]]));
    let f_inc = b2.func(t_ii, &[], &cat(&[&[0x20, 0x00], &i32c(1), &[0x6a]]));
    let fib_body = cat(&[
        &[0x20, 0x00],
        &i32c(2),
        &[0x48],
        &[0x04, 0x7f],
        &[0x20, 0x00],
        &[0x05],
        &[0x20, 0x00],
        &i32c(1),
        &[0x6b],
        &[0x10, 0x02],
        &[0x20, 0x00],
        &i32c(2),
        &[0x6b],
        &[0x10, 0x02],
        &[0x6a],
        &[0x0b],
    ]);
    let f_fib = b2.func(t_ii, &[], &fib_body);
    let tick_body = tick_body;
    let f_tick = b2.func(t_ii, &[], &tick_body);
    let f_init = b2.func(t_init, &[], &[]);
    let f_fb = b2.func(t_0i, &[], &i32c(0));
    let f_gt = b2.func(t_0i, &[], &i32c(0));
    assert_eq!((f_double, f_inc, f_fib, f_tick, f_init, f_fb, f_gt), (0, 1, 2, 3, 4, 5, 6));
    b2.table_min = Some(4);
    b2.elems.push((0, vec![f_double, f_inc]));
    b2.exports.push(("memory".into(), 2, 0));
    b2.exports.push(("doom_guest_init".into(), 0, f_init));
    b2.exports.push(("doom_guest_tick".into(), 0, f_tick));
    b2.exports.push(("doom_guest_fb_ptr".into(), 0, f_fb));
    b2.exports.push(("doom_guest_gametic".into(), 0, f_gt));
    let wasm = b2.build();
    let mut h = harness(&wasm, 65536);
    h.init(0, 0);
    // fib(10)=55; x&1=0 -> double(10)=20 -> 75
    assert_eq!(h.tick(10), 75);
    // fib(11)=89; x&1=1 -> inc(10)=11 -> 100
    assert_eq!(h.tick(11), 100);
    // deep-ish recursion sanity
    assert_eq!(h.tick(15), 621); // fib(15)=610, 15&1=1 -> inc(10)=11
}

#[test]
fn f64_conversions_and_compare() {
    // tick(x): i32.trunc_sat_f64_s( f64.convert_i32_s(x) * 2.5 )
    // Opcodes: f64.convert_i32_s=0xb7, f64.mul=0xa2, i32.trunc_sat_f64_s=fc 02.
    let b = cat(&[&[0x20, 0x00], &[0xb7], &f64c(2.5), &[0xa2], &[0xfc, 0x02]]); // f64.mul=0xa2
    assert_eq!(eval_tick(&b, &[], 4), 10);
    assert_eq!(eval_tick(&b, &[], -3), -7); // -7.5 trunc -> -7
    // trunc_sat overflow -> MAX; NaN -> 0
    let b = cat(&[&f64c(3.0e9), &[0xfc, 0x02]]);
    assert_eq!(eval_tick(&b, &[], 0), i32::MAX as i64);
    let b = cat(&[&f64c(f64::NAN), &[0xfc, 0x02]]);
    assert_eq!(eval_tick(&b, &[], 0), 0);
    let b = cat(&[&f64c(-3.0e9), &[0xfc, 0x02]]);
    assert_eq!(eval_tick(&b, &[], 0), i32::MIN as i64);
    // f64.lt = 0x63: tick(x) = (convert(x) < 1.0) ? 100 : 200
    let b = cat(&[
        &[0x20, 0x00],
        &[0xb7],
        &f64c(1.0),
        &[0x63], // f64.lt
        &[0x04, 0x7f],
        &i32c(100),
        &[0x05],
        &i32c(200),
        &[0x0b],
    ]);
    assert_eq!(eval_tick(&b, &[], 0), 100);
    assert_eq!(eval_tick(&b, &[], 5), 200);
    // f64.div: 7.0/2.0 trunc_sat = 3
    let b = cat(&[&f64c(7.0), &f64c(2.0), &[0xa3], &[0xfc, 0x02]]); // f64.div=0xa3
    assert_eq!(eval_tick(&b, &[], 0), 3);
    // f32 select passthrough: select(3, 4, cond)
    let b = cat(&[&i32c(3), &i32c(4), &[0x20, 0x00], &[0x1b]]);
    assert_eq!(eval_tick(&b, &[], 1), 3);
    assert_eq!(eval_tick(&b, &[], 0), 4);
}

#[test]
fn f64_compare_with_zero_operand() {
    // Regression (FixedDiv2 at tic 172): float_eq treated *either*
    // operand being ±0 as equality, so `ge(0.0, 2^31)` was true and
    // FixedDiv2(0, b) spuriously raised "divide by zero". Equality
    // must hold only for identical bits or when *both* are ±0.
    // Opcodes: f64.eq=0x61 ne=0x62 lt=0x63 gt=0x64 le=0x65 ge=0x66.
    let cmp = |a: f64, b: f64, op: u8| -> i64 {
        let body = cat(&[&f64c(a), &f64c(b), &[op]]);
        eval_tick(&body, &[], 0)
    };
    assert_eq!(cmp(0.0, 2147483648.0, 0x66), 0, "ge(0, 2^31)");
    assert_eq!(cmp(2147483648.0, 2147483648.0, 0x66), 1, "ge(2^31, 2^31)");
    assert_eq!(cmp(2147483648.0, 0.0, 0x66), 1, "ge(2^31, 0)");
    assert_eq!(cmp(0.0, 5.0, 0x61), 0, "eq(0, 5)");
    assert_eq!(cmp(5.0, 0.0, 0x61), 0, "eq(5, 0)");
    assert_eq!(cmp(0.0, -0.0, 0x61), 1, "eq(+0, -0)");
    assert_eq!(cmp(0.0, 0.0, 0x61), 1, "eq(0, 0)");
    assert_eq!(cmp(0.0, 5.0, 0x62), 1, "ne(0, 5)");
    assert_eq!(cmp(0.0, 0.0, 0x62), 0, "ne(0, 0)");
    assert_eq!(cmp(0.0, 5.0, 0x65), 1, "le(0, 5)");
    assert_eq!(cmp(5.0, 0.0, 0x65), 0, "le(5, 0)");
    assert_eq!(cmp(0.0, -2147483648.0, 0x63), 0, "lt(0, -2^31)");
    // FixedDiv2 shape: c = 0/115343360*65536 = 0; neither bound hit.
    let c0 = cat(&[
        &i32c(0),
        &[0xb7],
        &i32c(115343360),
        &[0xb7],
        &[0xa3],
        &f64c(65536.0),
        &[0xa2],
    ]);
    let ge = cat(&[&c0, &f64c(2147483648.0), &[0x66]]);
    assert_eq!(eval_tick(&ge, &[], 0), 0, "FixedDiv2 c=0 ge");
    let lt = cat(&[&c0, &f64c(-2147483648.0), &[0x63]]);
    assert_eq!(eval_tick(&lt, &[], 0), 0, "FixedDiv2 c=0 lt");
}

#[test]
fn globals_persist_across_ticks() {
    // global mut i32 = 40; tick(x): global += x; return global
    let wasm = tick_module_full(
        &cat(&[
            &[0x23, 0x00], // global.get 0
            &[0x20, 0x00],
            &[0x6a],
            &[0x24, 0x00], // global.set 0 (value consumed)
            &[0x23, 0x00],
        ]),
        &[],
        &[(true, i32c(40))],
        None,
    );
    let mut h = harness(&wasm, 65536);
    h.init(0, 0);
    assert_eq!(h.tick(2), 42);
    assert_eq!(h.tick(8), 50);
}

#[test]
fn loop_compiles_to_functkind_loop() {
    let body = cat(&[
        &i32c(0),
        &[0x21, 0x01],
        &i32c(1),
        &[0x21, 0x02],
        &[0x02, 0x40],
        &[0x03, 0x40],
        &[0x20, 0x01],
        &[0x20, 0x02],
        &[0x6a],
        &[0x21, 0x01],
        &[0x20, 0x02],
        &i32c(1),
        &[0x6a],
        &[0x21, 0x02],
        &[0x20, 0x02],
        &[0x20, 0x00],
        &[0x4a],
        &[0x0d, 0x01],
        &[0x0c, 0x00],
        &[0x0b],
        &[0x0b],
        &[0x20, 0x01],
    ]);
    let wasm = tick_module(&body, &[I32, I32]);
    let m = parse_module(&wasm).unwrap();
    let prog = lower_module(&m, &LowerConfig { mem_bytes: Some(65536) }).unwrap();
    let ir = lower_program(&prog).unwrap();
    assert!(
        ir.functions.iter().any(|f| matches!(f.kind, FuncKind::Loop(_))),
        "expected a FuncKind::Loop in IR, kinds: {:?}",
        ir.functions.iter().map(|f| f.kind).collect::<Vec<_>>()
    );
    let mut h = harness(&wasm, 65536);
    h.init(0, 0);
    assert_eq!(h.tick(50), 1275);
}

#[test]
fn loop_fallthrough_exits_loop() {
    // Regression: completing a loop iteration without branching to the
    // header must exit into the following sequence (while-style loop:
    // `br_if 0` continues, fallthrough exits). The loop previously
    // treated fallthrough as continue and never exited.
    // tick(n) = sum_{i=0}^{n-1} i with locals i=1, sum=2.
    let body = cat(&[
        &i32c(0),
        &[0x21, 0x01],
        &i32c(0),
        &[0x21, 0x02],
        &[0x02, 0x40], // block
        &[0x03, 0x40], // loop
        &[0x20, 0x02],
        &[0x20, 0x01],
        &[0x6a],
        &[0x21, 0x02],
        &[0x20, 0x01],
        &i32c(1),
        &[0x6a],
        &[0x22, 0x01],
        &[0x20, 0x00],
        &[0x48], // i32.lt_s
        &[0x0d, 0x00],
        &[0x0b],
        &[0x0b],
        &[0x20, 0x02],
    ]);
    assert_eq!(eval_tick(&body, &[I32, I32], 10), 45);
    assert_eq!(eval_tick(&body, &[I32, I32], 0), 0);
}

#[test]
fn loop_break_and_outer_exit_search() {
    // Regression (R_CheckPlane shape): rotated for-loop with two exits:
    // `br_if 1` (break to inner block, "found") and `br_if 2` (exit to
    // enclosing block, "exhausted"), plus a found-path `br 1` out of
    // the enclosing block. Locals: x=1, limit=2, result=3. tick(start)
    // scans mem[1000+x] for a byte != 0xff, x in [start, 21):
    // found -> x+1000, exhausted -> -x.
    let mut data = vec![0xffu8; 64];
    data[10] = 0;
    let body = cat(&[
        &[0x20, 0x00], // local.get 0 (start)
        &[0x21, 0x01], // local.set 1 (x)
        &i32c(21),
        &[0x21, 0x02], // local.set 2 (limit)
        &[0x02, 0x40], // block $F
        &[0x02, 0x40], // block $A
        &[0x02, 0x40], // block $B
        &[0x03, 0x40], // loop $L
        &i32c(1000),
        &[0x20, 0x01],
        &[0x6a], // i32.add
        &load8u(0),
        &i32c(255),
        &[0x47], // i32.ne
        &[0x0d, 0x01], // br_if 1 -> $B (found)
        &[0x20, 0x01],
        &i32c(1),
        &[0x6a],
        &[0x22, 0x01], // local.tee 1 (x++)
        &[0x20, 0x02],
        &[0x46], // i32.eq (x == limit)
        &[0x0d, 0x02], // br_if 2 -> $A (exhausted)
        &[0x0c, 0x00], // br 0 -> $L
        &[0x0b], // end loop
        &[0x0b], // end $B
        // found path (inside $A): result = x + 1000; br 1 -> $F
        &[0x20, 0x01],
        &i32c(1000),
        &[0x6a],
        &[0x21, 0x03],
        &[0x0c, 0x01],
        &[0x0b], // end $A
        // exhausted path (inside $F): result = -x
        &i32c(0),
        &[0x20, 0x01],
        &[0x6b], // i32.sub
        &[0x21, 0x03],
        &[0x0b], // end $F
        &[0x20, 0x03],
    ]);
    let wasm = tick_module_full(
        &body,
        &[I32, I32, I32],
        &[],
        Some(vec![(1000, data)]),
    );
    let mut h = harness(&wasm, 65536);
    h.init(0, 0);
    assert_eq!(h.tick(0), 1010, "found at x=10");
    assert_eq!(h.tick(10), 1010, "found immediately");
    assert_eq!(h.tick(11), -21, "exhausted at x=21");
}

#[test]
fn do_while_wide_store_memset_loop() {
    // Regression (inlined memset in R_CheckPlane found path): do-while
    // loop with local.tee counter, wide stores, `ne` continue test.
    // tick(n) fills mem[1000+21 .. 1000+341] with 0xff and returns the
    // final offset (341). Locals: ptr=1, off=2.
    let store64 = [0x37, 0x00, 0x00];
    let store16 = [0x3b, 0x00, 0x00];
    let body = cat(&[
        &i32c(1000),
        &[0x21, 0x01],
        &i32c(21),
        &[0x21, 0x02],
        &[0x03, 0x40], // loop
        &[0x20, 0x01],
        &[0x20, 0x02],
        &[0x6a],
        &i64c(-1),
        &store64,
        &[0x20, 0x01],
        &[0x20, 0x02],
        &[0x6a],
        &i32c(8),
        &[0x6a],
        &i32c(65535),
        &store16,
        &[0x20, 0x02],
        &i32c(10),
        &[0x6a],
        &[0x22, 0x02], // local.tee 2
        &i32c(341),
        &[0x47], // i32.ne
        &[0x0d, 0x00], // br_if 0 -> loop
        &[0x0b], // end loop
        &[0x20, 0x02],
    ]);
    assert_eq!(eval_tick(&body, &[I32, I32], 0), 341);
}

#[test]
fn runtime_ctx_64mib_option() {
    let mut ctx = RuntimeCtx::with_linear_mem_size(
        64 * 1024 * 1024,
        ExBudget::unlimited(),
        false,
        &[],
    );
    assert_eq!(ctx.linear_mem().len(), 64 * 1024 * 1024);
    let wad_at = 16 * 1024 * 1024;
    let wad_len = 28_795_076usize;
    ctx.linear_mem_mut()[wad_at] = 0xAA;
    ctx.resize_linear_mem(32 * 1024 * 1024);
    assert_eq!(ctx.linear_mem().len(), 32 * 1024 * 1024);
    assert_eq!(ctx.linear_mem()[wad_at], 0xAA, "prefix preserved on shrink");
    ctx.resize_linear_mem(64 * 1024 * 1024);
    assert_eq!(ctx.linear_mem()[wad_at + wad_len - 1], 0);
    // default remains 32 MiB
    let d = RuntimeCtx::new(ExBudget::unlimited(), false, &[]);
    assert_eq!(d.linear_mem().len(), 32 * 1024 * 1024);
}

/// Regression: a zero-parameter defined function must be a dummy-arg
/// closure in the pack tree, not a body inlined (and thus executed,
/// re-entering the pack builder) at pack-construction time. `f_zero`
/// calls `f_helper` through the pack, which recursed forever before.
#[test]
fn zero_param_function_calling_another() {
    let mut b = Builder::new();
    let t_tick = b.ty(&[I32], &[I32]);
    let t_init = b.ty(&[I32, I32], &[]);
    let t_zero = b.ty(&[], &[I32]);
    let t_helper = b.ty(&[I32], &[I32]);
    // Function indices in declaration order: tick=0, init=1, fb=2,
    // gametic=3, zero=4, helper=5.
    // tick(x) = zero()
    let f_tick = b.func(t_tick, &[], &[0x10, 4]);
    let f_init = b.func(t_init, &[], &[]);
    let f_fb = b.func(t_zero, &[], &i32c(65536));
    let f_gt = b.func(t_zero, &[], &i32c(7));
    // zero() = helper(41)
    let body_zero = cat(&[&i32c(41), &[0x10, 5]]);
    let f_zero = b.func(t_zero, &[], &body_zero);
    // helper(x) = x + 1
    let body_helper = cat(&[&[0x20, 0x00], &i32c(1), &[0x6a]]);
    let f_helper = b.func(t_helper, &[], &body_helper);
    assert_eq!(
        (f_tick, f_init, f_fb, f_gt, f_zero, f_helper),
        (0, 1, 2, 3, 4, 5)
    );
    b.exports.push(("memory".into(), 2, 0));
    b.exports.push(("doom_guest_init".into(), 0, f_init));
    b.exports.push(("doom_guest_tick".into(), 0, f_tick));
    b.exports.push(("doom_guest_fb_ptr".into(), 0, f_fb));
    b.exports.push(("doom_guest_gametic".into(), 0, f_gt));
    let wasm = b.build();
    let mut h = harness(&wasm, 65536);
    h.init(0, 0);
    assert_eq!(h.tick(123), 42);
    // fb_info exercises the other zero-parameter export path.
    let out = h
        .lazy
        .call_closure_in_ctx(h.fb_info_fn, VAL_UNIT, &mut h.ctx)
        .expect("fb_info_fn");
    let (tag, fields) = h.ctx.raw_constr_fields(out).expect("fb_info Constr 0");
    assert_eq!(tag, 0);
    assert_eq!(fields.len(), 2);
    assert_eq!((fields[0] as i64) >> 1, 65536);
    assert_eq!((fields[1] as i64) >> 1, 7);
}

#[test]
fn doom_guest_end_to_end_lowering_gate() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("doom/build/doom_guest.wasm");
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!(
            "skipping doom gate: {} absent (build via doom/scripts/build_guest.sh)",
            path.display()
        );
        return;
    };
    let t0 = Instant::now();
    let m = parse_module(&bytes).expect("parse doom_guest");
    let census = wasm2uplc::module::census(&m);
    assert_eq!(census.len(), 75, "doom_guest must have exactly 75 unique opcodes");
    let cfg = LowerConfig {
        mem_bytes: Some(64 * 1024 * 1024),
    };
    let prog = lower_module(&m, &cfg).expect("lower doom_guest (zero unsupported opcodes)");
    let flat = uplcrane::encode_program(&prog);
    let decoded = uplcrane::decode_program(&flat).expect("doom flat decode");
    assert_eq!(uplcrane::encode_program(&decoded), flat);
    let t_lower = t0.elapsed();
    let t1 = Instant::now();
    let ir = lower_program(&decoded).expect("doom ir lowering");
    let lazy = JitEngine::new()
        .expect("engine")
        .compile_lazy(
            ir,
            JitConfig {
                track_budget: false,
                capture_clif: false,
                opt_level: OptLevel::Speed,
            },
        )
        .expect("doom lazy compile");
    let t_lazy = t1.elapsed();
    let mut ctx = lazy.new_ctx(ExBudget::unlimited());
    ctx.resize_linear_mem(64 * 1024 * 1024);
    let mut lazy = lazy;
    let root = lazy.execute_val_in_ctx(&mut ctx).expect("doom entry");
    let (tag, fields) = ctx.raw_constr_fields(root).expect("doom root");
    assert_eq!(tag, 0);
    // The DOOM guest exports the key/sound wrappers and the net
    // wrappers, so its entry carries the full optional tail
    // [key_down, key_up, sound_ptr, init_net, net_tick].
    assert_eq!(fields.len(), 8);
    // Netplay smoke on the real guest (when the WAD is present):
    // init_net via fields[6], then three lockstep net_tick calls via
    // fields[7]; fb_info must report gametic == 3.
    let wad_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("doom/assets/freedoom1.wad");
    if let Ok(wad) = std::fs::read(&wad_path) {
        let fields: Vec<_> = fields.to_vec();
        ctx.linear_mem_mut()[16 * 1024 * 1024..16 * 1024 * 1024 + wad.len()].copy_from_slice(&wad);
        let cfg = (2 << 3) | (1 << 6) | (1 << 10); // slot 0, coop, skill 2, E1M1
        let v = lazy
            .call_closure_in_ctx(fields[6], encode_fixnum(16 * 1024 * 1024), &mut ctx)
            .expect("init_net wad_ptr");
        let v = lazy
            .call_closure_in_ctx(v, encode_fixnum(wad.len() as i64), &mut ctx)
            .expect("init_net wad_len");
        let _v = lazy
            .call_closure_in_ctx(v, encode_fixnum(cfg), &mut ctx)
            .expect("init_net cfg");
        // packed ticcmd: fwd=50 | buttons(attack)=1<<24
        let cmd0 = 50 | (1 << 24);
        let cmd1 = 50 | (25 << 8) | (1 << 24);
        for tic in 1..=3i64 {
            let v = lazy
                .call_closure_in_ctx(fields[7], encode_fixnum(tic), &mut ctx)
                .expect("net_tick tic");
            let v = lazy
                .call_closure_in_ctx(v, encode_fixnum(cmd0), &mut ctx)
                .expect("net_tick p0");
            let v = lazy
                .call_closure_in_ctx(v, encode_fixnum(cmd1), &mut ctx)
                .expect("net_tick p1");
            assert_eq!((v as i64) >> 1, 0x6464, "net_tick state hp=100/100");
        }
        let out = lazy
            .call_closure_in_ctx(fields[2], VAL_UNIT, &mut ctx)
            .expect("fb_info after net tics");
        let (_, fb_fields) = ctx.raw_constr_fields(out).expect("fb_info Constr 0");
        assert_eq!((fb_fields[1] as i64) >> 1, 3, "gametic after 3 net tics");
    }
    let _ = VAL_UNIT;
    eprintln!(
        "doom gate: flat {} bytes, parse+lower {:?}, lazy init {:?}, tick/fb smoke next",
        flat.len(),
        t_lower,
        t_lazy
    );
    assert!(
        t_lazy < std::time::Duration::from_secs(2),
        "doom lazy Tier-2 startup must be < 2s (lazy {:?}, offline lower {:?})",
        t_lazy,
        t_lower
    );
}

#[test]
fn checkplane_combined_regression() {
    // Faithful combined pattern: guard + search loop (br_if 1 found /
    // br_if 2 exhausted) + found path with inlined wide-store memset
    // do-while + br out of enclosing block. Locals x=1 limit=2
    // result=3 ptr=4 off=5.
    let mut data = vec![0xffu8; 64];
    data[10] = 0;
    let store64 = [0x37, 0x00, 0x00];
    let store16 = [0x3b, 0x00, 0x00];
    let body = cat(&[
        &[0x20, 0x00], &[0x21, 0x01],
        &i32c(21), &[0x21, 0x02],
        &[0x02, 0x40], // block $F
        &[0x02, 0x40], // block $A
        &[0x20, 0x01], &[0x20, 0x02], &[0x4e], // x >= limit (ge_s)
        &[0x0d, 0x00], // br_if 0 -> $A (guard)
        &[0x02, 0x40], // block $B
        &[0x03, 0x40], // loop $L
        &i32c(1000), &[0x20, 0x01], &[0x6a], &load8u(0), &i32c(255), &[0x47],
        &[0x0d, 0x01], // br_if 1 -> $B found
        &[0x20, 0x01], &i32c(1), &[0x6a], &[0x22, 0x01],
        &[0x20, 0x02], &[0x46],
        &[0x0d, 0x02], // br_if 2 -> $A exhausted
        &[0x0c, 0x00],
        &[0x0b], // end loop
        &[0x0b], // end $B
        // found path: memset loop then result=x+1000, br 1 -> $F
        &i32c(2000), &[0x21, 0x04],
        &i32c(21), &[0x21, 0x05],
        &[0x03, 0x40], // loop $M (memset)
        &[0x20, 0x04], &[0x20, 0x05], &[0x6a], &i64c(-1), &store64,
        &[0x20, 0x04], &[0x20, 0x05], &[0x6a], &i32c(8), &[0x6a], &i32c(65535), &store16,
        &[0x20, 0x05], &i32c(10), &[0x6a], &[0x22, 0x05], &i32c(341), &[0x47],
        &[0x0d, 0x00],
        &[0x0b], // end $M
        &[0x20, 0x01], &i32c(1000), &[0x6a], &[0x21, 0x03],
        &[0x0c, 0x01], // br 1 -> $F
        &[0x0b], // end $A
        &i32c(0), &[0x20, 0x01], &[0x6b], &[0x21, 0x03],
        &[0x0b], // end $F
        &[0x20, 0x03],
    ]);
    let wasm = tick_module_full(&body, &[I32, I32, I32, I32, I32], &[], Some(vec![(1000, data)]));
    let mut h = harness(&wasm, 65536);
    h.init(0, 0);
    assert_eq!(h.tick(0), 1010);
    assert_eq!(h.tick(10), 1010);
    assert_eq!(h.tick(11), -21);
    assert_eq!(h.tick(25), -25);
    // memset filled [2021, 2341] with 0xff
    assert!(h.ctx.linear_mem()[2021..2341].iter().all(|&b| b == 0xff));
}

#[test]
fn sound_ptr_export_extends_entry_to_six_fields() {
    // A module exporting doom_guest_sound_ptr (but no key wrappers)
    // lowers to Constr 0 [init, tick, fb_info, 0, 0, sound_ptr_fn]:
    // absent optional slots are fixnum 0, present ones are closures.
    // Modules without any optional export keep the legacy 3-field
    // shape (asserted by `harness` above).
    let mut b = Builder::new();
    let t_tick = b.ty(&[I32], &[I32]);
    let t_init = b.ty(&[I32, I32], &[]);
    let t0 = b.ty(&[], &[I32]);
    let f_tick = b.func(t_tick, &[], &i32c(7));
    let f_init = b.func(t_init, &[], &[]);
    let f_fb = b.func(t0, &[], &i32c(65536));
    let f_gt = b.func(t0, &[], &i32c(7));
    let f_sound = b.func(t0, &[], &i32c(4242));
    b.exports.push(("memory".into(), 2, 0));
    b.exports.push(("doom_guest_init".into(), 0, f_init));
    b.exports.push(("doom_guest_tick".into(), 0, f_tick));
    b.exports.push(("doom_guest_fb_ptr".into(), 0, f_fb));
    b.exports.push(("doom_guest_gametic".into(), 0, f_gt));
    b.exports.push(("doom_guest_sound_ptr".into(), 0, f_sound));
    let wasm = b.build();

    let m = parse_module(&wasm).expect("parse");
    let prog = lower_module(&m, &LowerConfig { mem_bytes: Some(65536) }).expect("lower");
    let flat = uplcrane::encode_program(&prog);
    let decoded = uplcrane::decode_program(&flat).expect("decode");
    let ir = lower_program(&decoded).expect("ir");
    let mut lazy = JitEngine::new().expect("engine").compile_lazy(
        ir,
        JitConfig { track_budget: false, capture_clif: false, opt_level: OptLevel::Speed },
    ).expect("lazy");
    let mut ctx = lazy.new_ctx(ExBudget::unlimited());
    ctx.resize_linear_mem(65536);
    let root = lazy.execute_val_in_ctx(&mut ctx).expect("entry");
    let (tag, fields) = ctx.raw_constr_fields(root).expect("root Constr 0");
    assert_eq!(tag, 0);
    assert_eq!(fields.len(), 6);
    assert_eq!(fields[3], encode_fixnum(0));
    assert_eq!(fields[4], encode_fixnum(0));
    let out = lazy.call_closure_in_ctx(fields[5], VAL_UNIT, &mut ctx).expect("sound_ptr_fn");
    assert_eq!((out as i64) >> 1, 4242);
}

#[test]
fn net_exports_extend_entry_to_eight_fields() {
    // A module exporting doom_guest_init_net (3 i32 params, void) and
    // doom_guest_net_tick (3 i32 params -> i32 sum) lowers to
    // Constr 0 [init, tick, fb_info, 0, 0, 0, init_net_fn, net_tick_fn]:
    // slots 3..5 are fixnum 0 (key/sound absent), slot 6 sequences its
    // call to unit, slot 7 returns the i32 result fixnum-encoded.
    let mut b = Builder::new();
    let t_tick = b.ty(&[I32], &[I32]);
    let t_init = b.ty(&[I32, I32], &[]);
    let t0 = b.ty(&[], &[I32]);
    let t_net_init = b.ty(&[I32, I32, I32], &[]);
    let t_net_tick = b.ty(&[I32, I32, I32], &[I32]);
    let f_tick = b.func(t_tick, &[], &i32c(7));
    let f_init = b.func(t_init, &[], &[]);
    let f_fb = b.func(t0, &[], &i32c(65536));
    let f_gt = b.func(t0, &[], &i32c(7));
    let f_net_init = b.func(t_net_init, &[], &[]);
    // net_tick body: local.get 0, local.get 1, i32.add, local.get 2, i32.add
    let sum_body = cat(&[
        &[0x20, 0x00],
        &[0x20, 0x01],
        &[0x6a],
        &[0x20, 0x02],
        &[0x6a],
    ]);
    let f_net_tick = b.func(t_net_tick, &[], &sum_body);
    b.exports.push(("memory".into(), 2, 0));
    b.exports.push(("doom_guest_init".into(), 0, f_init));
    b.exports.push(("doom_guest_tick".into(), 0, f_tick));
    b.exports.push(("doom_guest_fb_ptr".into(), 0, f_fb));
    b.exports.push(("doom_guest_gametic".into(), 0, f_gt));
    b.exports.push(("doom_guest_init_net".into(), 0, f_net_init));
    b.exports.push(("doom_guest_net_tick".into(), 0, f_net_tick));
    let wasm = b.build();

    let m = parse_module(&wasm).expect("parse");
    let prog = lower_module(&m, &LowerConfig { mem_bytes: Some(65536) }).expect("lower");
    let flat = uplcrane::encode_program(&prog);
    let decoded = uplcrane::decode_program(&flat).expect("decode");
    let ir = lower_program(&decoded).expect("ir");
    let mut lazy = JitEngine::new().expect("engine").compile_lazy(
        ir,
        JitConfig {
            track_budget: false,
            capture_clif: false,
            opt_level: OptLevel::Speed,
        },
    ).expect("lazy");
    let mut ctx = lazy.new_ctx(ExBudget::unlimited());
    ctx.resize_linear_mem(65536);
    let root = lazy.execute_val_in_ctx(&mut ctx).expect("entry");
    let (tag, fields) = ctx.raw_constr_fields(root).expect("root Constr 0");
    let fields: Vec<_> = fields.to_vec();
    assert_eq!(tag, 0);
    assert_eq!(fields.len(), 8);
    assert_eq!(fields[3], encode_fixnum(0));
    assert_eq!(fields[4], encode_fixnum(0));
    assert_eq!(fields[5], encode_fixnum(0));
    // init_net_fn: curried 3 applications, result unit.
    let v = lazy.call_closure_in_ctx(fields[6], encode_fixnum(16), &mut ctx).expect("init_net arg0");
    let v = lazy.call_closure_in_ctx(v, encode_fixnum(100), &mut ctx).expect("init_net arg1");
    let v = lazy.call_closure_in_ctx(v, encode_fixnum(5), &mut ctx).expect("init_net arg2");
    assert_eq!(v, VAL_UNIT);
    // net_tick_fn: curried 3 applications, result fixnum 10+20+12.
    let v = lazy.call_closure_in_ctx(fields[7], encode_fixnum(10), &mut ctx).expect("net_tick tic");
    let v = lazy.call_closure_in_ctx(v, encode_fixnum(20), &mut ctx).expect("net_tick p0");
    let v = lazy.call_closure_in_ctx(v, encode_fixnum(12), &mut ctx).expect("net_tick p1");
    assert_eq!((v as i64) >> 1, 42);
}
