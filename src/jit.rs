use cranelift_codegen::binemit::Reloc;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types;
use cranelift_codegen::ir::{
    AbiParam, BlockArg, ExtFuncData, ExternalName, FuncRef, InstBuilder, MemFlags, SigRef,
    Signature, UserExternalName,
};
use cranelift_codegen::isa::{CallConv, TargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{Context, FinalizedMachReloc, FinalizedRelocTarget};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use std::collections::HashMap;
use std::fmt;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::ast::{Builtin, Constant, EvalError, EvalResult, ExBudget, Name, Program, Term, cost};
use crate::baseline_jit::{
    BaselineCompiledProgram, BaselineStats, BaselineStubs, compile_baseline_with_pools,
};
use crate::flat_ast::FlatAst;
use crate::ir::{
    ConstId, DirectCaseTarget, FuncId, FuncKind, IrExpr, IrFunc, IrModule, LocalId, ReadbackInfo,
    VarRef, lower_program,
};
use crate::ir_inline::{
    InlineFrame, MAX_INLINE_DEPTH, MAX_INLINE_GROWTH, ScanOutcome,
    direct_target, inline_eligible, resolve_capture,
};
use crate::iranges::{self, IntRange, ModuleSummaries};
use crate::runtime::{
    CLOSURE_HEADER_SIZE, CONSTR_HEADER_SIZE, CTX_OFF_BUMP_END, CTX_OFF_BUMP_PTR,
    CTX_OFF_CPU_BUDGET, CTX_OFF_LAZY_INNER, CTX_OFF_LINEAR_MEM_BASE, CTX_OFF_LINEAR_MEM_LEN,
    CTX_OFF_MEM_BUDGET, ClosureObj, DELAY_HEADER_SIZE,
    HEAP_ARRAY, HEAP_BYTESTRING, HEAP_CONSTR, HEAP_LIST, ListObj,
    RuntimeCtx, SLICE_OFF_DATA_PTR,
    SLICE_OFF_LEN, TAG_CLOSURE, TAG_DELAY, TAG_HEAP, TAG_MASK, VAL_ERR, VAL_FALSE, VAL_TRUE,
    VAL_UNIT, Val, rt_alloc_slow, rt_apply_slow, rt_builtin_1, rt_builtin_2, rt_builtin_3,
    rt_builtin_4, rt_builtin_6, rt_case_coerce, rt_const, rt_error, rt_force_slow, rt_make_builtin,
    rt_mem_copy_fast, rt_mem_move_fast, rt_mem_set_fast,
    rt_out_of_budget, rt_type_error,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptLevel {
    None,
    Speed,
}

/// Outcome of the proven-fixnum fast path in `FnCompiler`.
enum ProvenEmit {
    NotProven,
    Diverged,
    RawInt(cranelift_codegen::ir::Value),
    Tagged(cranelift_codegen::ir::Value),
}

/// Outcome of fusing a comparison condition into a branch predicate.
enum CondEmit {
    NotProven,
    Diverged,
    Pred(cranelift_codegen::ir::Value),
    /// `EqualsInteger(IfThenElse(c, t, e), k)` fused to `c`'s predicate
    /// (possibly inverted). The skipped inner-branch core costs one step
    /// plus the taken branch's wrapper steps on exactly one side; the
    /// caller charges `then_steps` at the top of the taken (`pred`-true)
    /// branch and `else_steps` at the top of the other branch, so
    /// taken-path spending matches the boxed path bit-for-bit.
    FusedIf01 {
        pred: cranelift_codegen::ir::Value,
        then_steps: i64,
        else_steps: i64,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct JitConfig {
    pub track_budget: bool,
    pub capture_clif: bool,
    pub opt_level: OptLevel,
}

impl Default for JitConfig {
    fn default() -> Self {
        Self {
            track_budget: true,
            capture_clif: false,
            opt_level: OptLevel::Speed,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CompileTimings {
    pub codegen: Duration,
    pub link: Duration,
    pub code_bytes: usize,
    pub func_count: usize,
}

#[derive(Debug, Clone)]
pub struct JitCompileError {
    pub message: String,
}

impl JitCompileError {
    pub(crate) fn new(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
        }
    }
}

impl fmt::Display for JitCompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JIT compile error: {}", self.message)
    }
}

impl std::error::Error for JitCompileError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub(crate) enum RtHelper {
    AllocSlow = 0,
    Const = 1,
    MakeBuiltin = 2,
    ApplySlow = 3,
    ForceSlow = 4,
    Builtin1 = 5,
    Builtin2 = 6,
    Builtin3 = 7,
    Builtin4 = 8,
    Builtin6 = 9,
    Error = 10,
    TypeError = 11,
    OutOfBudget = 12,
    CaseCoerce = 13,
    LazyCompile = 14,
    MemSetFast = 15,
    MemCopyFast = 16,
    MemMoveFast = 17,
}

impl RtHelper {
    pub(crate) fn addr(index: u32) -> Result<usize, JitCompileError> {
        Ok(match index {
            0 => rt_alloc_slow as *const () as usize,
            1 => rt_const as *const () as usize,
            2 => rt_make_builtin as *const () as usize,
            3 => rt_apply_slow as *const () as usize,
            4 => rt_force_slow as *const () as usize,
            5 => rt_builtin_1 as *const () as usize,
            6 => rt_builtin_2 as *const () as usize,
            7 => rt_builtin_3 as *const () as usize,
            8 => rt_builtin_4 as *const () as usize,
            9 => rt_builtin_6 as *const () as usize,
            10 => rt_error as *const () as usize,
            11 => rt_type_error as *const () as usize,
            12 => rt_out_of_budget as *const () as usize,
            13 => rt_case_coerce as *const () as usize,
            14 => rt_lazy_compile as *const () as usize,
            15 => rt_mem_set_fast as *const () as usize,
            16 => rt_mem_copy_fast as *const () as usize,
            17 => rt_mem_move_fast as *const () as usize,
            _ => return Err(JitCompileError::new(format!("unknown rt helper {index}"))),
        })
    }
}

pub(crate) struct JitMemory {
    pub(crate) base: *mut u8,
    pub(crate) size: usize,
}

// Machine code bytes inside `JitMemory` are immutable and thread-safe once finalized.
unsafe impl Send for JitMemory {}
unsafe impl Sync for JitMemory {}

impl Drop for JitMemory {
    fn drop(&mut self) {
        if !self.base.is_null() && self.size > 0 {
            unsafe {
                crate::exec_mem::free(self.base, self.size);
            }
        }
    }
}

pub(crate) struct CompiledObj {
    code: Vec<u8>,
    relocs: Vec<FinalizedMachReloc>,
    user_funcs: Vec<UserExternalName>,
}

fn patch_obj_relocs<F>(
    obj: &CompiledObj,
    base_addr: usize,
    fn_offset: usize,
    resolve_local_func: F,
) -> Result<(), JitCompileError>
where
    F: Fn(u32) -> Result<usize, JitCompileError>,
{
    for reloc in &obj.relocs {
        let patch_addr = base_addr + fn_offset + (reloc.offset as usize);
        let target_addr: usize = match &reloc.target {
            FinalizedRelocTarget::Func(local_off) => base_addr + fn_offset + (*local_off as usize),
            FinalizedRelocTarget::ExternalName(ExternalName::User(uref)) => {
                let uname = obj
                    .user_funcs
                    .get(uref.index())
                    .ok_or_else(|| JitCompileError::new("invalid user func ref"))?;
                match uname.namespace {
                    0 => resolve_local_func(uname.index)?,
                    1 => RtHelper::addr(uname.index)?,
                    ns => {
                        return Err(JitCompileError::new(format!(
                            "unknown user namespace {ns}"
                        )));
                    }
                }
            }
            other => {
                return Err(JitCompileError::new(format!(
                    "unsupported relocation target: {other:?}"
                )));
            }
        };

        unsafe {
            match reloc.kind {
                Reloc::Abs8 => {
                    let val = (target_addr as i64).wrapping_add(reloc.addend) as u64;
                    ptr::write_unaligned(patch_addr as *mut u64, val);
                }
                Reloc::Abs4 => {
                    let val = (target_addr as i64).wrapping_add(reloc.addend) as u32;
                    ptr::write_unaligned(patch_addr as *mut u32, val);
                }
                Reloc::Arm64Call => {
                    let delta = (target_addr as isize)
                        .wrapping_add(reloc.addend as isize)
                        .wrapping_sub(patch_addr as isize);
                    if (delta & 3) != 0 || !(-(1 << 27)..(1 << 27)).contains(&delta) {
                        return Err(JitCompileError::new(format!(
                            "Arm64Call out of range: delta={delta}"
                        )));
                    }
                    let mut insn = ptr::read_unaligned(patch_addr as *const u32);
                    insn = (insn & 0xFC00_0000) | (((delta >> 2) as u32) & 0x03FF_FFFF);
                    ptr::write_unaligned(patch_addr as *mut u32, insn);
                }
                Reloc::X86CallPCRel4 | Reloc::X86PCRel4 => {
                    let delta = (target_addr as i64)
                        .wrapping_add(reloc.addend)
                        .wrapping_sub(patch_addr as i64);
                    if !(i32::MIN as i64..=i32::MAX as i64).contains(&delta) {
                        return Err(JitCompileError::new(format!(
                            "X86PCRel4 out of range: delta={delta}"
                        )));
                    }
                    ptr::write_unaligned(patch_addr as *mut i32, delta as i32);
                }
                other => {
                    return Err(JitCompileError::new(format!(
                        "unsupported relocation kind: {other:?}"
                    )));
                }
            }
        }
    }
    Ok(())
}

impl JitMemory {
    fn link(
        objs: Vec<CompiledObj>,
        entry_idx: usize,
        apply_idx: usize,
    ) -> Result<(Self, usize, usize), JitCompileError> {
        let mut func_offsets = Vec::with_capacity(objs.len());
        let mut total_size = 0usize;
        for obj in &objs {
            total_size = (total_size + 15) & !15;
            func_offsets.push(total_size);
            total_size += obj.code.len().max(4);
        }
        let page_size = crate::exec_mem::page_size();
        let alloc_size = ((total_size + page_size - 1) / page_size) * page_size;
        let alloc_size = alloc_size.max(page_size);

        // macOS/aarch64 allocates RWX MAP_JIT directly; every other
        // platform allocates RW and flips to RX after patching (W^X).
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let base_u8 = unsafe { crate::exec_mem::alloc_rwx(alloc_size) };
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let base_u8 = unsafe { crate::exec_mem::alloc_rw(alloc_size) };

        if base_u8.is_null() {
            return Err(JitCompileError::new("executable memory allocation failed for JIT memory"));
        }
        let mem = Self {
            base: base_u8,
            size: alloc_size,
        };

        unsafe {
            crate::exec_mem::begin_jit_write();
        }

        let base_addr = base_u8 as usize;
        for (fn_idx, obj) in objs.iter().enumerate() {
            let fn_offset = func_offsets[fn_idx];
            unsafe {
                ptr::copy_nonoverlapping(obj.code.as_ptr(), base_u8.add(fn_offset), obj.code.len());
            }
        }

        let patch_res: Result<(), JitCompileError> = (|| {
            for (fn_idx, obj) in objs.iter().enumerate() {
                let fn_offset = func_offsets[fn_idx];
                patch_obj_relocs(obj, base_addr, fn_offset, |idx| {
                    Ok(base_addr + func_offsets[idx as usize])
                })?;
            }
            Ok(())
        })();
        unsafe {
            crate::exec_mem::end_jit_write(base_u8, alloc_size);
        }
        patch_res?;

        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        unsafe {
            if !crate::exec_mem::protect_rx(base_u8, alloc_size) {
                return Err(JitCompileError::new("failed to make JIT memory executable (RX)"));
            }
        }

        let entry_addr = base_addr + func_offsets[entry_idx];
        let apply_tramp_addr = base_addr + func_offsets[apply_idx];
        Ok((mem, entry_addr, apply_tramp_addr))
    }
}

pub(crate) const STANDARD_SLAB_BYTES: usize = 512 * 1024;

pub(crate) struct SlabPool {
    free: Mutex<Vec<JitMemory>>,
    pub(crate) page_size: usize,
    pub(crate) rwx_allowed: AtomicBool,
}

impl SlabPool {
    pub(crate) fn new() -> Self {
        let page_size = crate::exec_mem::page_size();
        Self {
            free: Mutex::new(Vec::new()),
            page_size,
            rwx_allowed: AtomicBool::new(true),
        }
    }

    pub(crate) fn standard_slab_size(&self) -> usize {
        ((STANDARD_SLAB_BYTES + self.page_size - 1) / self.page_size) * self.page_size
    }

    pub(crate) fn acquire(&self, min_size: usize) -> Result<Option<JitMemory>, JitCompileError> {
        let std_size = self.standard_slab_size();
        if min_size <= std_size {
            if let Some(slab) = self.free.lock().expect("slab pool lock").pop() {
                return Ok(Some(slab));
            }
        }
        let alloc_size = ((min_size.max(STANDARD_SLAB_BYTES) + self.page_size - 1) / self.page_size)
            * self.page_size;

        let base = unsafe { crate::exec_mem::alloc_rwx(alloc_size) };

        if base.is_null() {
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            {
                self.rwx_allowed.store(false, Ordering::Relaxed);
                return Ok(None);
            }
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            return Err(JitCompileError::new(
                "executable memory allocation failed for slab pool",
            ));
        }

        Ok(Some(JitMemory {
            base,
            size: alloc_size,
        }))
    }

    pub(crate) fn release(&self, mem: JitMemory) {
        if mem.size == self.standard_slab_size() {
            let mut guard = self.free.lock().expect("slab pool lock");
            if guard.len() < 64 {
                guard.push(mem);
            }
        }
    }
}

pub(crate) struct LazySlab {
    mem: JitMemory,
    cursor: usize,
    recyclable: bool,
}

pub(crate) struct LazyCodePool {
    slabs: Vec<LazySlab>,
    page_size: usize,
    slab_pool: Option<Arc<SlabPool>>,
    rwx_allowed: bool,
}

impl Drop for LazyCodePool {
    fn drop(&mut self) {
        if let Some(pool) = &self.slab_pool {
            for s in self.slabs.drain(..) {
                if s.recyclable {
                    pool.release(s.mem);
                }
            }
        }
    }
}

impl LazyCodePool {
    pub(crate) fn new_with_pool(slab_pool: Arc<SlabPool>) -> Self {
        Self {
            slabs: Vec::new(),
            page_size: slab_pool.page_size,
            rwx_allowed: slab_pool.rwx_allowed.load(Ordering::Relaxed),
            slab_pool: Some(slab_pool),
        }
    }

    fn ensure_slab(&mut self, need: usize) -> Result<Option<(usize, bool)>, JitCompileError> {
        let need_new_slab = match self.slabs.last() {
            Some(s) => ((s.cursor + 15) & !15) + need > s.mem.size,
            None => true,
        };
        if !need_new_slab {
            return Ok(Some((self.slabs.len() - 1, false)));
        }
        if let Some(pool) = &self.slab_pool {
            match pool.acquire(need)? {
                Some(mem) => {
                    self.slabs.push(LazySlab {
                        mem,
                        cursor: 0,
                        recyclable: true,
                    });
                    return Ok(Some((self.slabs.len() - 1, true)));
                }
                None => {
                    self.rwx_allowed = false;
                    return Ok(None);
                }
            }
        }
        let raw_size = STANDARD_SLAB_BYTES.max(need);
        let alloc_size = ((raw_size + self.page_size - 1) / self.page_size) * self.page_size;

        let base = unsafe { crate::exec_mem::alloc_rwx(alloc_size) };

        if base.is_null() {
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            {
                self.rwx_allowed = false;
                return Ok(None);
            }
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            return Err(JitCompileError::new(
                "executable memory allocation failed for lazy pool",
            ));
        }
        self.slabs.push(LazySlab {
            mem: JitMemory {
                base,
                size: alloc_size,
            },
            cursor: 0,
            recyclable: false,
        });
        Ok(Some((self.slabs.len() - 1, false)))
    }

    pub(crate) fn emit_bytes(&mut self, bytes: &[u8]) -> Result<usize, JitCompileError> {
        let code_len = bytes.len().max(4);
        let need = (code_len + 15) & !15;

        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        if !self.rwx_allowed {
            return self.emit_isolated_bytes(bytes);
        }

        let Some((slab_idx, _)) = self.ensure_slab(need)? else {
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            return self.emit_isolated_bytes(bytes);
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            unreachable!();
        };

        let slab = &mut self.slabs[slab_idx];
        let fn_offset = (slab.cursor + 15) & !15;
        let base_u8 = slab.mem.base;
        let base_addr = base_u8 as usize;

        unsafe {
            crate::exec_mem::begin_jit_write();
            ptr::copy_nonoverlapping(bytes.as_ptr(), base_u8.add(fn_offset), bytes.len());
            crate::exec_mem::end_jit_write(base_u8.add(fn_offset), code_len);
        }

        slab.cursor = fn_offset + need;
        Ok(base_addr + fn_offset)
    }

    pub(crate) fn emit(&mut self, obj: &CompiledObj) -> Result<usize, JitCompileError> {
        let code_len = obj.code.len().max(4);
        let need = (code_len + 15) & !15;

        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        if !self.rwx_allowed {
            return self.emit_isolated_page(obj);
        }

        let Some((slab_idx, _)) = self.ensure_slab(need)? else {
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            return self.emit_isolated_page(obj);
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            unreachable!();
        };

        let slab = &mut self.slabs[slab_idx];
        let fn_offset = (slab.cursor + 15) & !15;
        let base_u8 = slab.mem.base;
        let base_addr = base_u8 as usize;

        unsafe {
            crate::exec_mem::begin_jit_write();
        }

        let write_res = (|| -> Result<(), JitCompileError> {
            unsafe {
                ptr::copy_nonoverlapping(obj.code.as_ptr(), base_u8.add(fn_offset), obj.code.len());
            }
            patch_obj_relocs(obj, base_addr, fn_offset, |idx| {
                Err(JitCompileError::new(format!(
                    "unexpected direct inter-func reloc fn{idx} in lazy JIT"
                )))
            })
        })();

        unsafe {
            crate::exec_mem::end_jit_write(base_u8.add(fn_offset), code_len);
        }

        write_res?;
        slab.cursor = fn_offset + need;
        Ok(base_addr + fn_offset)
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    fn emit_isolated_bytes(&mut self, bytes: &[u8]) -> Result<usize, JitCompileError> {
        let code_len = bytes.len().max(4);
        let alloc_size = ((code_len + self.page_size - 1) / self.page_size) * self.page_size;
        let base_u8 = unsafe { crate::exec_mem::alloc_rw(alloc_size) };
        if base_u8.is_null() {
            return Err(JitCompileError::new(
                "executable memory allocation failed for baseline isolated page",
            ));
        }
        let mem = JitMemory {
            base: base_u8,
            size: alloc_size,
        };
        let base_addr = base_u8 as usize;
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), base_u8, bytes.len());
            if !crate::exec_mem::protect_rx(base_u8, alloc_size) {
                return Err(JitCompileError::new(
                    "failed to make isolated page executable in baseline JIT",
                ));
            }
        }
        self.slabs.push(LazySlab {
            mem,
            cursor: alloc_size,
            recyclable: false,
        });
        Ok(base_addr)
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    fn emit_isolated_page(&mut self, obj: &CompiledObj) -> Result<usize, JitCompileError> {
        let code_len = obj.code.len().max(4);
        let alloc_size = ((code_len + self.page_size - 1) / self.page_size) * self.page_size;
        let base_u8 = unsafe { crate::exec_mem::alloc_rw(alloc_size) };
        if base_u8.is_null() {
            return Err(JitCompileError::new(
                "executable memory allocation failed for lazy isolated page",
            ));
        }
        let mem = JitMemory {
            base: base_u8,
            size: alloc_size,
        };
        let base_addr = base_u8 as usize;
        unsafe {
            ptr::copy_nonoverlapping(obj.code.as_ptr(), base_u8, obj.code.len());
        }
        patch_obj_relocs(obj, base_addr, 0, |idx| {
            Err(JitCompileError::new(format!(
                "unexpected direct inter-func reloc fn{idx} in lazy JIT"
            )))
        })?;
        unsafe {
            if !crate::exec_mem::protect_rx(base_u8, alloc_size) {
                return Err(JitCompileError::new(
                    "failed to make isolated page executable in lazy JIT",
                ));
            }
        }
        self.slabs.push(LazySlab {
            mem,
            cursor: alloc_size,
            recyclable: false,
        });
        Ok(base_addr)
    }
}

pub struct CompiledProgram {
    _memory: JitMemory,
    entry_addr: usize,
    apply_tramp_addr: usize,
    constants: Vec<Constant>,
    track_budget: bool,
    readback_table: Vec<Option<(bool, ReadbackInfo)>>,
    pub clif_ir: Option<String>,
    pub timings: CompileTimings,
}

impl CompiledProgram {
    pub fn execute(&self, budget: ExBudget) -> EvalResult {
        self.execute_with_stats(budget).0
    }

    pub fn execute_with_stats(&self, budget: ExBudget) -> (EvalResult, usize) {
        let mut ctx = self.new_ctx(budget);
        let res = self.execute_in_ctx(&mut ctx, budget);
        let bytes = ctx.arena_bytes_used();
        (res, bytes)
    }

    pub fn new_ctx(&self, budget: ExBudget) -> RuntimeCtx {
        RuntimeCtx::new(budget, self.track_budget, &self.constants)
    }

    pub fn execute_in_ctx(&self, ctx: &mut RuntimeCtx, budget: ExBudget) -> EvalResult {
        ctx.reset(budget, self.track_budget);
        let entry_fn: extern "C" fn(*mut RuntimeCtx, *const Val) -> Val =
            unsafe { std::mem::transmute(self.entry_addr) };
        let val = entry_fn(ctx as *mut RuntimeCtx, ptr::null());
        let result = ctx.val_to_output(val);
        let budget_spent = if self.track_budget {
            ctx.spent()
        } else {
            ExBudget::new(0, 0)
        };
        EvalResult {
            value: result,
            budget_spent,
            logs: std::mem::take(&mut ctx.logs),
        }
    }

    pub fn execute_val_in_ctx(&self, ctx: &mut RuntimeCtx, budget: ExBudget) -> Val {
        ctx.reset(budget, self.track_budget);
        let entry_fn: extern "C" fn(*mut RuntimeCtx, *const Val) -> Val =
            unsafe { std::mem::transmute(self.entry_addr) };
        entry_fn(ctx as *mut RuntimeCtx, ptr::null())
    }

    #[inline]
    pub fn call_closure_in_ctx(&self, ctx: &mut RuntimeCtx, func: Val, arg: Val) -> Val {
        if (func & TAG_MASK) == TAG_CLOSURE {
            let base = (func - TAG_CLOSURE) as *const u8;
            let obj = unsafe { &*(base as *const ClosureObj) };
            let env_ptr = unsafe { base.add(CLOSURE_HEADER_SIZE) as *const Val };
            let tramp: extern "C" fn(*mut RuntimeCtx, usize, *const Val, Val) -> Val =
                unsafe { std::mem::transmute(self.apply_tramp_addr) };
            return tramp(ctx as *mut RuntimeCtx, obj.code_ptr, env_ptr, arg);
        }
        unsafe { rt_apply_slow(ctx as *mut RuntimeCtx, func, arg) }
    }

    pub fn execute_term(&self, budget: ExBudget) -> Result<Term, EvalError> {
        let mut ctx = self.new_ctx(budget);
        let entry_fn: extern "C" fn(*mut RuntimeCtx, *const Val) -> Val =
            unsafe { std::mem::transmute(self.entry_addr) };
        let val = entry_fn(&mut ctx as *mut RuntimeCtx, ptr::null());
        discharge_jit_val(&ctx, val, &self.readback_table)
    }
}

fn discharge_jit_val(
    ctx: &RuntimeCtx,
    v: Val,
    table: &[Option<(bool, ReadbackInfo)>],
) -> Result<Term, EvalError> {
    ctx.val_to_term_with(v, &|c, val| {
        let tag = val & TAG_MASK;
        if tag == TAG_CLOSURE || tag == TAG_DELAY {
            let obj_ptr = (val - tag) as *const u8;
            let meta = unsafe { *(obj_ptr.add(8) as *const u64) };
            let func_id = (meta >> 32) as usize;
            let env_len = (meta & 0xffff_ffff) as usize;
            let header_size = if tag == TAG_CLOSURE {
                CLOSURE_HEADER_SIZE
            } else {
                DELAY_HEADER_SIZE
            };
            let env_ptr = unsafe { obj_ptr.add(header_size) as *const Val };
            let env_slice = unsafe { std::slice::from_raw_parts(env_ptr, env_len) };
            if let Some(Some((is_closure, rb))) = table.get(func_id) {
                let init_depth = if *is_closure { 1 } else { 0 };
                return Some(
                    discharge_jit_ast(c, &rb.ast_body, init_depth, rb, env_slice, table).map(
                        |body| {
                            if *is_closure {
                                Term::Lam {
                                    param: "v".into(),
                                    body: Box::new(body),
                                }
                            } else {
                                Term::Delay(Box::new(body))
                            }
                        },
                    ),
                );
            }
            return Some(Err(EvalError::TypeError(
                "readback metadata missing for JIT closure/delay".into(),
            )));
        }
        None
    })
}

pub(crate) fn discharge_jit_ast(
    ctx: &RuntimeCtx,
    term: &Term,
    depth: usize,
    rb: &ReadbackInfo,
    env_slice: &[Val],
    table: &[Option<(bool, ReadbackInfo)>],
) -> Result<Term, EvalError> {
    match term {
        Term::Var(name) => {
            if name.index == 0 {
                return Ok(Term::Var(name.clone()));
            }
            if name.index <= depth {
                Ok(Term::Var(Name {
                    text: name.text.clone(),
                    index: name.index,
                }))
            } else {
                let rel = name.index - depth;
                let slot = rb
                    .capture_rel_indices
                    .iter()
                    .position(|&r| r == rel)
                    .ok_or_else(|| EvalError::UnboundVariable(name.text.clone()))?;
                discharge_jit_val(ctx, env_slice[slot], table)
            }
        }
        Term::Lam { param, body } => Ok(Term::Lam {
            param: param.clone(),
            body: Box::new(discharge_jit_ast(ctx, body, depth + 1, rb, env_slice, table)?),
        }),
        Term::Delay(inner) => Ok(Term::Delay(Box::new(discharge_jit_ast(
            ctx, inner, depth, rb, env_slice, table,
        )?))),
        Term::Force(inner) => Ok(Term::Force(Box::new(discharge_jit_ast(
            ctx, inner, depth, rb, env_slice, table,
        )?))),
        Term::Apply(f, a) => Ok(Term::Apply(
            Box::new(discharge_jit_ast(ctx, f, depth, rb, env_slice, table)?),
            Box::new(discharge_jit_ast(ctx, a, depth, rb, env_slice, table)?),
        )),
        Term::Constant(c) => Ok(Term::Constant(c.clone())),
        Term::Error => Ok(Term::Error),
        Term::Builtin(b) => Ok(Term::Builtin(*b)),
        Term::Constr { tag, fields } => {
            let mut out = Vec::with_capacity(fields.len());
            for f in fields {
                out.push(discharge_jit_ast(ctx, f, depth, rb, env_slice, table)?);
            }
            Ok(Term::Constr {
                tag: *tag,
                fields: out,
            })
        }
        Term::Case {
            scrutinee,
            branches,
        } => {
            let mut out = Vec::with_capacity(branches.len());
            for br in branches {
                out.push(discharge_jit_ast(ctx, br, depth, rb, env_slice, table)?);
            }
            Ok(Term::Case {
                scrutinee: Box::new(discharge_jit_ast(
                    ctx, scrutinee, depth, rb, env_slice, table,
                )?),
                branches: out,
            })
        }
    }
}

struct LazySharedTramps {
    _pool: LazyCodePool,
    clo_tramp_addr: usize,
    del_tramp_addr: usize,
    c_entry_thunk_addr: usize,
    apply_tramp_addr: usize,
}

impl LazySharedTramps {
    fn new(isa: &dyn TargetIsa, slab_pool: Arc<SlabPool>) -> Result<Self, JitCompileError> {
        let mut pool = LazyCodePool::new_with_pool(slab_pool);
        let mut clif_ctx = Context::new();
        let mut fb_ctx = FunctionBuilderContext::new();
        let mut ctrl_plane = ControlPlane::default();

        let clo_obj = compile_lazy_dispatch_trampoline(
            true,
            isa,
            &mut clif_ctx,
            &mut fb_ctx,
            &mut ctrl_plane,
        )?;
        let del_obj = compile_lazy_dispatch_trampoline(
            false,
            isa,
            &mut clif_ctx,
            &mut fb_ctx,
            &mut ctrl_plane,
        )?;
        let entry_obj = compile_lazy_c_entry_trampoline(
            isa,
            &mut clif_ctx,
            &mut fb_ctx,
            &mut ctrl_plane,
        )?;
        let apply_obj = compile_apply_trampoline(
            isa,
            &mut clif_ctx,
            &mut fb_ctx,
            &mut ctrl_plane,
        )?;

        let clo_tramp_addr = pool.emit(&clo_obj)?;
        let del_tramp_addr = pool.emit(&del_obj)?;
        let c_entry_thunk_addr = pool.emit(&entry_obj)?;
        let apply_tramp_addr = pool.emit(&apply_obj)?;

        Ok(Self {
            _pool: pool,
            clo_tramp_addr,
            del_tramp_addr,
            c_entry_thunk_addr,
            apply_tramp_addr,
        })
    }
}

pub struct JitEngine {
    isa_none: Arc<dyn TargetIsa>,
    isa_speed: Arc<dyn TargetIsa>,
    slab_pool: Arc<SlabPool>,
    // None only where the baseline JIT is unsupported (Windows
    // x86_64); the Cranelift Lazy path does not need the stubs.
    baseline_stubs: Option<Arc<BaselineStubs>>,
    lazy_tramps: Arc<LazySharedTramps>,
}

#[derive(Debug, Clone, Copy)]
pub struct LazyStats {
    pub total_funcs: usize,
    pub compiled_funcs: usize,
    pub init_codegen: Duration,
    pub init_link: Duration,
    pub lazy_compile: Duration,
    pub code_bytes: usize,
}

struct LazyCompiler {
    ir: Arc<IrModule>,
    isa: Arc<dyn TargetIsa>,
    config: JitConfig,
    code_table_ptr: usize,
    inner_ptr: usize,
    clif_ctx: Context,
    fb_ctx: FunctionBuilderContext,
    ctrl_plane: ControlPlane,
    pool: LazyCodePool,
    compiled_addrs: Vec<usize>,
    compiled_count: usize,
    code_bytes: usize,
    lazy_compile_ns: u64,
    summaries: std::sync::Arc<ModuleSummaries>,
}

struct LazyInner {
    code_table: Box<[AtomicUsize]>,
    constants: Vec<Constant>,
    track_budget: bool,
    readback_table: Vec<Option<(bool, ReadbackInfo)>>,
    compiler: Mutex<LazyCompiler>,
}

// `LazyCompiler` contains raw/opaque Cranelift state only touched under `compiler` Mutex.
unsafe impl Send for LazyCompiler {}
unsafe impl Send for LazyInner {}
unsafe impl Sync for LazyInner {}

pub struct LazyCompiledProgram {
    inner: Box<LazyInner>,
    entry_addr: usize,
    c_entry_thunk_addr: usize,
    apply_tramp_addr: usize,
    _lazy_tramps: Arc<LazySharedTramps>,
    init_codegen: Duration,
    init_link: Duration,
    total_funcs: usize,
}

impl LazyCompiledProgram {
    pub fn execute(&self, budget: ExBudget) -> EvalResult {
        self.execute_with_stats(budget).0
    }

    pub fn execute_with_stats(&self, budget: ExBudget) -> (EvalResult, usize) {
        let mut ctx = self.new_ctx(budget);
        let res = self.execute_in_ctx(&mut ctx, budget);
        let bytes = ctx.arena_bytes_used();
        (res, bytes)
    }

    pub fn new_ctx(&self, budget: ExBudget) -> RuntimeCtx {
        RuntimeCtx::new(budget, self.inner.track_budget, &self.inner.constants)
    }

    pub fn execute_in_ctx(&self, ctx: &mut RuntimeCtx, budget: ExBudget) -> EvalResult {
        ctx.reset(budget, self.inner.track_budget);
        ctx.lazy_inner = (&*self.inner as *const LazyInner) as usize;
        let thunk: extern "C" fn(*mut RuntimeCtx, *const Val, usize) -> Val =
            unsafe { std::mem::transmute(self.c_entry_thunk_addr) };
        let val = thunk(ctx as *mut RuntimeCtx, ptr::null(), self.entry_addr);
        let result = ctx.val_to_output(val);
        let budget_spent = if self.inner.track_budget {
            ctx.spent()
        } else {
            ExBudget::new(0, 0)
        };
        EvalResult {
            value: result,
            budget_spent,
            logs: std::mem::take(&mut ctx.logs),
        }
    }

    pub fn execute_term(&self, budget: ExBudget) -> Result<Term, EvalError> {
        let mut ctx = self.new_ctx(budget);
        ctx.lazy_inner = (&*self.inner as *const LazyInner) as usize;
        let thunk: extern "C" fn(*mut RuntimeCtx, *const Val, usize) -> Val =
            unsafe { std::mem::transmute(self.c_entry_thunk_addr) };
        let val = thunk(&mut ctx as *mut RuntimeCtx, ptr::null(), self.entry_addr);
        discharge_jit_val(&ctx, val, &self.inner.readback_table)
    }

    fn prepare_stepping(&self, ctx: &mut RuntimeCtx) {
        ctx.lazy_inner = (&*self.inner as *const LazyInner) as usize;
        ctx.cpu_budget = ctx.initial_budget.cpu;
        ctx.mem_budget = ctx.initial_budget.mem;
        ctx.error = None;
    }

    fn val_or_err(&self, ctx: &RuntimeCtx, val: Val) -> Result<Val, EvalError> {
        if val == VAL_ERR {
            return Err(ctx
                .error
                .clone()
                .unwrap_or(EvalError::ExplicitError));
        }
        Ok(val)
    }

    /// Execute the entry term in a host-owned context without resetting it.
    ///
    /// Unlike [`Self::execute_in_ctx`], this does *not* rewind `ctx` to its
    /// constant baseline: the host owns the arena/pool lifecycle (see
    /// `RuntimeCtx::save_watermark` / `reset_to_watermark`), which is what
    /// interactive stepping needs. Budgets are restored from
    /// `ctx.initial_budget` and any sticky error is cleared first.
    pub fn execute_val_in_ctx(
        &mut self,
        ctx: &mut RuntimeCtx,
    ) -> Result<Val, EvalError> {
        self.prepare_stepping(ctx);
        let thunk: extern "C" fn(*mut RuntimeCtx, *const Val, usize) -> Val =
            unsafe { std::mem::transmute(self.c_entry_thunk_addr) };
        let val = thunk(ctx as *mut RuntimeCtx, ptr::null(), self.entry_addr);
        self.val_or_err(ctx, val)
    }

    /// Call a closure `Val` in a host-owned context without resetting it.
    ///
    /// Lazy closures dispatch through the shared lazy trampoline on first
    /// call (compiling the underlying Tier-2 function on demand). Budgets
    /// are restored from `ctx.initial_budget` and any sticky error is
    /// cleared first; arena/pool rewinding is the host's job via
    /// `RuntimeCtx::save_watermark` / `reset_to_watermark`.
    pub fn call_closure_in_ctx(
        &mut self,
        closure: Val,
        arg: Val,
        ctx: &mut RuntimeCtx,
    ) -> Result<Val, EvalError> {
        self.prepare_stepping(ctx);
        let val = if (closure & TAG_MASK) == TAG_CLOSURE {
            let base = (closure - TAG_CLOSURE) as *const u8;
            let obj = unsafe { &*(base as *const ClosureObj) };
            let env_ptr = unsafe { base.add(CLOSURE_HEADER_SIZE) as *const Val };
            let tramp: extern "C" fn(*mut RuntimeCtx, usize, *const Val, Val) -> Val =
                unsafe { std::mem::transmute(self.apply_tramp_addr) };
            tramp(ctx as *mut RuntimeCtx, obj.code_ptr, env_ptr, arg)
        } else {
            unsafe { rt_apply_slow(ctx as *mut RuntimeCtx, closure, arg) }
        };
        self.val_or_err(ctx, val)
    }

    pub fn stats(&self) -> LazyStats {
        let comp = self.inner.compiler.lock().expect("lazy compiler lock");
        LazyStats {
            total_funcs: self.total_funcs,
            compiled_funcs: comp.compiled_count,
            init_codegen: self.init_codegen,
            init_link: self.init_link,
            lazy_compile: Duration::from_nanos(comp.lazy_compile_ns),
            code_bytes: comp.code_bytes,
        }
    }
}

unsafe extern "C" fn rt_lazy_compile(inner_ptr: usize, func_id: u64) -> usize {
    let inner = unsafe { &*(inner_ptr as *const LazyInner) };
    let mut comp = inner.compiler.lock().expect("lazy compiler lock");
    let idx = func_id as usize;
    if comp.compiled_addrs[idx] != 0 {
        return comp.compiled_addrs[idx];
    }
    let t0 = Instant::now();
    let ir_arc = comp.ir.clone();
    let isa_arc = comp.isa.clone();
    let track_budget = comp.config.track_budget;
    let lazy_ctx = Some((comp.code_table_ptr, comp.inner_ptr));
    let func_ir = &ir_arc.functions[idx];
    let summaries = comp.summaries.clone();
    let LazyCompiler {
        ref mut clif_ctx,
        ref mut fb_ctx,
        ref mut ctrl_plane,
        ref mut pool,
        ref compiled_addrs,
        ..
    } = *comp;
    let obj = compile_ir_func(
        func_ir,
        &*isa_arc,
        clif_ctx,
        fb_ctx,
        ctrl_plane,
        track_budget,
        lazy_ctx,
        None,
        &ir_arc.constants,
        Some(&compiled_addrs[..]),
        Some(&*ir_arc),
        Some(&summaries),
    )
    .expect("lazy function compilation failed");
    let addr = pool.emit(&obj).expect("lazy pool emit failed");
    let code_len = obj.code.len();
    let dt = t0.elapsed().as_nanos() as u64;
    comp.compiled_addrs[idx] = addr;
    comp.compiled_count += 1;
    comp.code_bytes += code_len;
    comp.lazy_compile_ns += dt;
    inner.code_table[idx].store(addr, Ordering::Release);
    addr
}

pub struct TieredProgram {
    ast_for_promotion: FlatAst,
    baseline: BaselineCompiledProgram,
    isa: Arc<dyn TargetIsa>,
    slab_pool: Arc<SlabPool>,
    lazy_tramps: Arc<LazySharedTramps>,
    config: JitConfig,
    promote_after: u32,
    calls: AtomicU32,
    tier2: OnceLock<Arc<LazyCompiledProgram>>,
}

impl TieredProgram {
    fn maybe_tier2(&self) -> Option<&Arc<LazyCompiledProgram>> {
        if let Some(t2) = self.tier2.get() {
            return Some(t2);
        }
        let prev = self.calls.fetch_add(1, Ordering::Relaxed);
        if prev >= self.promote_after {
            let t2 = self.tier2.get_or_init(|| {
                let prog = Program {
                    version: self.ast_for_promotion.version,
                    term: self.ast_for_promotion.to_term(0),
                };
                let ir = lower_program(&prog).expect("tier2 lower failed");
                let lazy = compile_lazy_with_isa(
                    ir,
                    self.config,
                    self.isa.clone(),
                    self.slab_pool.clone(),
                    self.lazy_tramps.clone(),
                )
                .expect("tier2 compile failed");
                Arc::new(lazy)
            });
            Some(t2)
        } else {
            None
        }
    }

    pub fn is_promoted(&self) -> bool {
        self.tier2.get().is_some()
    }

    pub fn baseline_stats(&self) -> BaselineStats {
        self.baseline.stats()
    }

    pub fn new_ctx(&self, budget: ExBudget) -> RuntimeCtx {
        self.baseline.new_ctx(budget)
    }

    pub fn execute(&self, budget: ExBudget) -> EvalResult {
        self.execute_with_stats(budget).0
    }

    pub fn execute_with_stats(&self, budget: ExBudget) -> (EvalResult, usize) {
        if let Some(t2) = self.maybe_tier2() {
            t2.execute_with_stats(budget)
        } else {
            self.baseline.execute_with_stats(budget)
        }
    }

    pub fn execute_in_ctx(&self, ctx: &mut RuntimeCtx, budget: ExBudget) -> EvalResult {
        if let Some(t2) = self.maybe_tier2() {
            t2.execute_in_ctx(ctx, budget)
        } else {
            self.baseline.execute_in_ctx(ctx, budget)
        }
    }

    pub fn execute_term(&self, budget: ExBudget) -> Result<Term, EvalError> {
        self.baseline.execute_term(budget)
    }
}

impl JitEngine {
    pub fn new() -> Result<Self, JitCompileError> {
        let isa_none = build_isa("none")?;
        let isa_speed = build_isa("speed")?;
        let slab_pool = Arc::new(SlabPool::new());
        let baseline_stubs = match BaselineStubs::new() {
            Ok(stubs) => Some(Arc::new(stubs)),
            Err(e) if cfg!(all(windows, target_arch = "x86_64")) => {
                let _ = e;
                None
            }
            Err(e) => return Err(e),
        };
        let lazy_tramps = Arc::new(LazySharedTramps::new(&*isa_none, slab_pool.clone())?);
        Ok(Self {
            isa_none,
            isa_speed,
            slab_pool,
            baseline_stubs,
            lazy_tramps,
        })
    }

    pub fn compile(
        &self,
        ir: &IrModule,
        config: JitConfig,
    ) -> Result<CompiledProgram, JitCompileError> {
        let isa: &dyn TargetIsa = match config.opt_level {
            OptLevel::None => &*self.isa_none,
            OptLevel::Speed => &*self.isa_speed,
        };
        compile_with_isa(ir, config, isa)
    }

    pub fn compile_lazy(
        &self,
        ir: IrModule,
        config: JitConfig,
    ) -> Result<LazyCompiledProgram, JitCompileError> {
        let isa: Arc<dyn TargetIsa> = match config.opt_level {
            OptLevel::None => self.isa_none.clone(),
            OptLevel::Speed => self.isa_speed.clone(),
        };
        compile_lazy_with_isa(
            ir,
            config,
            isa,
            self.slab_pool.clone(),
            self.lazy_tramps.clone(),
        )
    }

    pub fn compile_baseline(
        &self,
        ast: FlatAst,
        config: JitConfig,
    ) -> Result<BaselineCompiledProgram, JitCompileError> {
        let stubs = self.baseline_stubs.clone().ok_or_else(|| {
            JitCompileError::new(crate::baseline_jit::BASELINE_UNSUPPORTED_MSG)
        })?;
        compile_baseline_with_pools(ast, config, self.slab_pool.clone(), stubs)
    }

    pub fn compile_tiered(
        &self,
        ast: FlatAst,
        config: JitConfig,
        promote_after: u32,
    ) -> Result<TieredProgram, JitCompileError> {
        let ast_clone = ast.clone();
        let baseline = self.compile_baseline(ast, config)?;
        let isa: Arc<dyn TargetIsa> = match config.opt_level {
            OptLevel::None => self.isa_none.clone(),
            OptLevel::Speed => self.isa_speed.clone(),
        };
        Ok(TieredProgram {
            ast_for_promotion: ast_clone,
            baseline,
            isa,
            slab_pool: self.slab_pool.clone(),
            lazy_tramps: self.lazy_tramps.clone(),
            config,
            promote_after,
            calls: AtomicU32::new(0),
            tier2: OnceLock::new(),
        })
    }
}

fn build_isa(opt_level: &str) -> Result<Arc<dyn TargetIsa>, JitCompileError> {
    let mut flag_builder = settings::builder();
    flag_builder
        .set("opt_level", opt_level)
        .map_err(|e| JitCompileError::new(e.to_string()))?;
    #[cfg(not(debug_assertions))]
    flag_builder
        .set("enable_verifier", "false")
        .map_err(|e| JitCompileError::new(e.to_string()))?;
    flag_builder
        .set("use_colocated_libcalls", "false")
        .map_err(|e| JitCompileError::new(e.to_string()))?;
    flag_builder
        .set("is_pic", "false")
        .map_err(|e| JitCompileError::new(e.to_string()))?;
    flag_builder
        .set("preserve_frame_pointers", "true")
        .map_err(|e| JitCompileError::new(e.to_string()))?;

    let isa_builder = cranelift_native::builder()
        .map_err(|e| JitCompileError::new(format!("native ISA unavailable: {e}")))?;
    isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| JitCompileError::new(e.to_string()))
}

pub fn compile_jit(ir: &IrModule, config: JitConfig) -> Result<CompiledProgram, JitCompileError> {
    let opt = match config.opt_level {
        OptLevel::None => "none",
        OptLevel::Speed => "speed",
    };
    let isa = build_isa(opt)?;
    compile_with_isa(ir, config, &*isa)
}

fn compile_with_isa(
    ir: &IrModule,
    config: JitConfig,
    isa: &dyn TargetIsa,
) -> Result<CompiledProgram, JitCompileError> {
    let t_cg = Instant::now();
    let mut clif_ctx = Context::new();
    let mut fb_ctx = FunctionBuilderContext::new();
    let mut ctrl_plane = ControlPlane::default();
    let mut objs = Vec::with_capacity(ir.functions.len() + 1);
    let mut clif_dump = if config.capture_clif {
        Some(String::new())
    } else {
        None
    };
    // Interprocedural `Env`/return facts, computed once per module so every
    // function's proven fixnum fast paths can see through captures.
    let summaries = iranges::module_summaries(ir);

    for func_ir in &ir.functions {
        let obj = compile_ir_func(
            func_ir,
            isa,
            &mut clif_ctx,
            &mut fb_ctx,
            &mut ctrl_plane,
            config.track_budget,
            None,
            clif_dump.as_mut(),
            &ir.constants,
            None,
            Some(ir),
            Some(&summaries),
        )?;
        objs.push(obj);
    }

    let trampoline_idx = objs.len();
    let trampoline = compile_trampoline(
        ir.entry,
        isa,
        &mut clif_ctx,
        &mut fb_ctx,
        &mut ctrl_plane,
        clif_dump.as_mut(),
    )?;
    objs.push(trampoline);
    let apply_tramp_idx = objs.len();
    let apply_tramp = compile_apply_trampoline(isa, &mut clif_ctx, &mut fb_ctx, &mut ctrl_plane)?;
    objs.push(apply_tramp);
    let codegen = t_cg.elapsed();

    let code_bytes: usize = objs.iter().map(|o| o.code.len()).sum();
    let func_count = objs.len();

    let t_link = Instant::now();
    let (memory, entry_addr, apply_tramp_addr) =
        JitMemory::link(objs, trampoline_idx, apply_tramp_idx)?;
    let link = t_link.elapsed();

    let readback_table = ir
        .functions
        .iter()
        .map(|f| {
            f.readback
                .as_ref()
                .map(|rb| (matches!(f.kind, FuncKind::Closure), rb.clone()))
        })
        .collect();

    Ok(CompiledProgram {
        _memory: memory,
        entry_addr,
        apply_tramp_addr,
        constants: ir.constants.clone(),
        track_budget: config.track_budget,
        readback_table,
        clif_ir: clif_dump,
        timings: CompileTimings {
            codegen,
            link,
            code_bytes,
            func_count,
        },
    })
}

fn compile_lazy_with_isa(
    ir: IrModule,
    config: JitConfig,
    isa: Arc<dyn TargetIsa>,
    slab_pool: Arc<SlabPool>,
    lazy_tramps: Arc<LazySharedTramps>,
) -> Result<LazyCompiledProgram, JitCompileError> {
    let t_cg = Instant::now();
    let summaries = std::sync::Arc::new(iranges::module_summaries(&ir));
    let total_funcs = ir.functions.len();
    let entry_id = ir.entry;
    let constants = ir.constants.clone();
    let readback_table = ir
        .functions
        .iter()
        .map(|f| {
            f.readback
                .as_ref()
                .map(|rb| (matches!(f.kind, FuncKind::Closure), rb.clone()))
        })
        .collect();

    let mut table_vec = Vec::with_capacity(total_funcs);
    for _ in 0..total_funcs {
        table_vec.push(AtomicUsize::new(0));
    }
    let code_table = table_vec.into_boxed_slice();
    let code_table_ptr = code_table.as_ptr() as usize;

    let inner = Box::new(LazyInner {
        code_table,
        constants,
        track_budget: config.track_budget,
        readback_table,
        compiler: Mutex::new(LazyCompiler {
            ir: Arc::new(ir),
            isa: isa.clone(),
            config,
            code_table_ptr,
            inner_ptr: 0,
            clif_ctx: Context::new(),
            fb_ctx: FunctionBuilderContext::new(),
            ctrl_plane: ControlPlane::default(),
            pool: LazyCodePool::new_with_pool(slab_pool),
            compiled_addrs: vec![0; total_funcs],
            compiled_count: 0,
            code_bytes: 0,
            lazy_compile_ns: 0,
            summaries: summaries.clone(),
        }),
    });
    let inner_ptr = (&*inner as *const LazyInner) as usize;

    let (init_codegen, init_link, entry_addr) = {
        let mut comp = inner.compiler.lock().expect("lazy compiler lock");
        comp.inner_ptr = inner_ptr;
        let entry_summaries = comp.summaries.clone();
        let LazyCompiler {
            ref ir,
            ref mut clif_ctx,
            ref mut fb_ctx,
            ref mut ctrl_plane,
            ref mut pool,
            ref mut compiled_addrs,
            ref mut compiled_count,
            ref mut code_bytes,
            ..
        } = *comp;

        let entry_obj = compile_ir_func(
            &ir.functions[entry_id as usize],
            &*isa,
            clif_ctx,
            fb_ctx,
            ctrl_plane,
            config.track_budget,
            Some((code_table_ptr, inner_ptr)),
            None,
            &ir.constants,
            Some(&compiled_addrs[..]),
            Some(&**ir),
            Some(&entry_summaries),
        )?;
        let cg = t_cg.elapsed();

        let t_link = Instant::now();
        let clo_tramp_addr = lazy_tramps.clo_tramp_addr;
        let del_tramp_addr = lazy_tramps.del_tramp_addr;
        let entry_fn_addr = pool.emit(&entry_obj)?;

        for f in &ir.functions {
            let init_slot = match f.kind {
                FuncKind::Closure => clo_tramp_addr,
                FuncKind::Delay => del_tramp_addr,
                _ => 0,
            };
            inner.code_table[f.id as usize].store(init_slot, Ordering::Relaxed);
        }
        inner.code_table[entry_id as usize].store(entry_fn_addr, Ordering::Release);
        compiled_addrs[entry_id as usize] = entry_fn_addr;
        *compiled_count = 1;
        *code_bytes = entry_obj.code.len();
        let lk = t_link.elapsed();
        (cg, lk, entry_fn_addr)
    };

    Ok(LazyCompiledProgram {
        inner,
        entry_addr,
        c_entry_thunk_addr: lazy_tramps.c_entry_thunk_addr,
        apply_tramp_addr: lazy_tramps.apply_tramp_addr,
        _lazy_tramps: lazy_tramps,
        init_codegen,
        init_link,
        total_funcs,
    })
}

fn make_tail_sig(has_arg: bool) -> Signature {
    let mut sig = Signature::new(CallConv::Tail);
    sig.params.push(AbiParam::new(types::I64)); // ctx
    sig.params.push(AbiParam::new(types::I64)); // env
    if has_arg {
        sig.params.push(AbiParam::new(types::I64)); // arg
    }
    sig.returns.push(AbiParam::new(types::I64));
    sig
}

fn make_loop_sig(arity: usize) -> Signature {
    let mut sig = Signature::new(CallConv::Tail);
    sig.params.push(AbiParam::new(types::I64)); // ctx
    sig.params.push(AbiParam::new(types::I64)); // env
    for _ in 0..arity {
        sig.params.push(AbiParam::new(types::I64));
    }
    sig.returns.push(AbiParam::new(types::I64));
    sig
}

fn make_c_sig(isa: &dyn TargetIsa, nparams: usize, has_ret: bool) -> Signature {
    // `extern "C"` on the host target: System V on Unix, WindowsFastcall
    // (RCX/RDX/R8/R9 + shadow space) on x86_64-pc-windows-msvc. Every
    // Rust `extern "C"` runtime helper reached from JIT code, and every
    // JIT entrypoint Rust calls via transmute to `extern "C" fn`, goes
    // through this signature so the ABIs always match. The Tail-CC
    // signatures below are JIT-internal only (both sides Cranelift).
    let mut sig = Signature::new(isa.default_call_conv());
    for _ in 0..nparams {
        sig.params.push(AbiParam::new(types::I64));
    }
    if has_ret {
        sig.returns.push(AbiParam::new(types::I64));
    }
    sig
}

fn compile_trampoline(
    entry_id: FuncId,
    isa: &dyn TargetIsa,
    ctx: &mut Context,
    fb_ctx: &mut FunctionBuilderContext,
    ctrl_plane: &mut ControlPlane,
    clif_dump: Option<&mut String>,
) -> Result<CompiledObj, JitCompileError> {
    ctx.clear();
    ctx.func.signature = make_c_sig(isa, 2, true);
    let entry_uref = ctx.func.declare_imported_user_function(UserExternalName {
        namespace: 0,
        index: entry_id,
    });
    let entry_sig = ctx.func.import_signature(make_tail_sig(false));
    let entry_ref = ctx.func.import_function(ExtFuncData {
        name: ExternalName::user(entry_uref),
        signature: entry_sig,
        colocated: false,
    });

    {
        let mut b = FunctionBuilder::new(&mut ctx.func, fb_ctx);
        let block = b.create_block();
        b.append_block_params_for_function_params(block);
        b.switch_to_block(block);
        b.seal_block(block);
        let ctx_p = b.block_params(block)[0];
        let env_p = b.block_params(block)[1];
        let call = b.ins().call(entry_ref, &[ctx_p, env_p]);
        let res = b.inst_results(call)[0];
        b.ins().return_(&[res]);
        b.finalize();
    }

    if let Some(buf) = clif_dump {
        use std::fmt::Write as _;
        let _ = writeln!(buf, ";; __uplc_entry\n{}", ctx.func.display());
    }

    let compiled = ctx
        .compile(isa, ctrl_plane)
        .map_err(|e| JitCompileError::new(format!("trampoline compile failed: {}", e.inner)))?;
    let code = compiled.code_buffer().to_vec();
    let relocs = compiled.buffer.relocs().to_vec();
    let user_funcs = ctx
        .func
        .params
        .user_named_funcs()
        .values()
        .cloned()
        .collect();
    Ok(CompiledObj {
        code,
        relocs,
        user_funcs,
    })
}

fn compile_apply_trampoline(
    isa: &dyn TargetIsa,
    ctx: &mut Context,
    fb_ctx: &mut FunctionBuilderContext,
    ctrl_plane: &mut ControlPlane,
) -> Result<CompiledObj, JitCompileError> {
    ctx.clear();
    ctx.func.signature = make_c_sig(isa, 4, true); // (ctx, code_ptr, env_ptr, arg) -> Val
    let callee_sig = ctx.func.import_signature(make_tail_sig(true));

    {
        let mut b = FunctionBuilder::new(&mut ctx.func, fb_ctx);
        let block = b.create_block();
        b.append_block_params_for_function_params(block);
        b.switch_to_block(block);
        b.seal_block(block);
        let ctx_p = b.block_params(block)[0];
        let code_p = b.block_params(block)[1];
        let env_p = b.block_params(block)[2];
        let arg_p = b.block_params(block)[3];
        let call = b
            .ins()
            .call_indirect(callee_sig, code_p, &[ctx_p, env_p, arg_p]);
        let res = b.inst_results(call)[0];
        b.ins().return_(&[res]);
        b.finalize();
    }

    let compiled = ctx.compile(isa, ctrl_plane).map_err(|e| {
        JitCompileError::new(format!("apply trampoline compile failed: {}", e.inner))
    })?;
    Ok(CompiledObj {
        code: compiled.code_buffer().to_vec(),
        relocs: compiled.buffer.relocs().to_vec(),
        user_funcs: Vec::new(),
    })
}

fn compile_lazy_dispatch_trampoline(
    is_closure: bool,
    isa: &dyn TargetIsa,
    ctx: &mut Context,
    fb_ctx: &mut FunctionBuilderContext,
    ctrl_plane: &mut ControlPlane,
) -> Result<CompiledObj, JitCompileError> {
    ctx.clear();
    ctx.func.signature = make_tail_sig(is_closure);

    let lazy_uref = ctx.func.declare_imported_user_function(UserExternalName {
        namespace: 1,
        index: RtHelper::LazyCompile as u32,
    });
    let lazy_sig = ctx.func.import_signature(make_c_sig(isa, 2, true));
    let lazy_ref = ctx.func.import_function(ExtFuncData {
        name: ExternalName::user(lazy_uref),
        signature: lazy_sig,
        colocated: false,
    });
    let target_sig = ctx.func.import_signature(make_tail_sig(is_closure));

    {
        let mut b = FunctionBuilder::new(&mut ctx.func, fb_ctx);
        let block = b.create_block();
        b.append_block_params_for_function_params(block);
        b.switch_to_block(block);
        b.seal_block(block);

        let ctx_p = b.block_params(block)[0];
        let env_p = b.block_params(block)[1];
        let arg_p = if is_closure {
            Some(b.block_params(block)[2])
        } else {
            None
        };

        let flags = MemFlags::trusted();
        let meta = b.ins().load(types::I64, flags, env_p, -8);
        let func_id = b.ins().ushr_imm(meta, 32);
        let inner_v = b.ins().load(types::I64, flags, ctx_p, CTX_OFF_LAZY_INNER);
        let call = b.ins().call(lazy_ref, &[inner_v, func_id]);
        let real_fn = b.inst_results(call)[0];
        b.ins().store(flags, real_fn, env_p, -16);

        if let Some(arg) = arg_p {
            b.ins()
                .return_call_indirect(target_sig, real_fn, &[ctx_p, env_p, arg]);
        } else {
            b.ins()
                .return_call_indirect(target_sig, real_fn, &[ctx_p, env_p]);
        }
        b.finalize();
    }

    let (code, relocs) = {
        let compiled = ctx
            .compile(isa, ctrl_plane)
            .map_err(|e| JitCompileError::new(format!("lazy trampoline failed: {}", e.inner)))?;
        (
            compiled.code_buffer().to_vec(),
            compiled.buffer.relocs().to_vec(),
        )
    };
    let user_funcs = ctx
        .func
        .params
        .user_named_funcs()
        .values()
        .cloned()
        .collect();
    Ok(CompiledObj {
        code,
        relocs,
        user_funcs,
    })
}

fn compile_lazy_c_entry_trampoline(
    isa: &dyn TargetIsa,
    ctx: &mut Context,
    fb_ctx: &mut FunctionBuilderContext,
    ctrl_plane: &mut ControlPlane,
) -> Result<CompiledObj, JitCompileError> {
    ctx.clear();
    ctx.func.signature = make_c_sig(isa, 3, true);
    let entry_sig = ctx.func.import_signature(make_tail_sig(false));

    {
        let mut b = FunctionBuilder::new(&mut ctx.func, fb_ctx);
        let block = b.create_block();
        b.append_block_params_for_function_params(block);
        b.switch_to_block(block);
        b.seal_block(block);
        let ctx_p = b.block_params(block)[0];
        let env_p = b.block_params(block)[1];
        let fn_addr = b.block_params(block)[2];
        let call = b.ins().call_indirect(entry_sig, fn_addr, &[ctx_p, env_p]);
        let res = b.inst_results(call)[0];
        b.ins().return_(&[res]);
        b.finalize();
    }

    let compiled = ctx
        .compile(isa, ctrl_plane)
        .map_err(|e| JitCompileError::new(format!("lazy c entry failed: {}", e.inner)))?;
    Ok(CompiledObj {
        code: compiled.code_buffer().to_vec(),
        relocs: compiled.buffer.relocs().to_vec(),
        user_funcs: Vec::new(),
    })
}

fn compile_ir_func(
    ir_func: &IrFunc,
    isa: &dyn TargetIsa,
    ctx: &mut Context,
    fb_ctx: &mut FunctionBuilderContext,
    ctrl_plane: &mut ControlPlane,
    track_budget: bool,
    lazy_ctx: Option<(usize, usize)>,
    clif_dump: Option<&mut String>,
    constants: &[Constant],
    compiled_addrs: Option<&[usize]>,
    inline_module: Option<&IrModule>,
    summaries: Option<&ModuleSummaries>,
) -> Result<CompiledObj, JitCompileError> {
    ctx.clear();
    match ir_func.kind {
        FuncKind::Loop(arity) => {
            ctx.func.signature = make_loop_sig(arity);
        }
        FuncKind::Closure | FuncKind::CaseTarget(_) => {
            ctx.func.signature = make_tail_sig(true);
        }
        FuncKind::Entry | FuncKind::Delay => {
            ctx.func.signature = make_tail_sig(false);
        }
    }

    let closure_sig_ref = ctx.func.import_signature(make_tail_sig(true));
    let delay_sig_ref = ctx.func.import_signature(make_tail_sig(false));

    let mut builder = FunctionBuilder::new(&mut ctx.func, fb_ctx);
    let entry_block = builder.create_block();
    builder.append_block_params_for_function_params(entry_block);
    builder.switch_to_block(entry_block);
    builder.seal_block(entry_block);

    let ctx_val = builder.block_params(entry_block)[0];
    let env_val = builder.block_params(entry_block)[1];

    let mut locals = Vec::with_capacity(ir_func.num_locals as usize);
    for _ in 0..ir_func.num_locals {
        locals.push(builder.declare_var(types::I64));
    }
    // Linear-memory base/len and saturating exclusive-upper-bounds are pure
    // `notrap + readonly` values defined in `entry_block` so they dominate
    // every block — including inlined `MakeDelay` join bodies and `Case.direct`
    // targets. Cranelift's DCE eliminates any unused ones completely.
    let readonly = MemFlags::trusted().with_readonly();
    let mem_base = builder
        .ins()
        .load(types::I64, readonly, ctx_val, CTX_OFF_LINEAR_MEM_BASE);
    let mem_len = builder
        .ins()
        .load(types::I64, readonly, ctx_val, CTX_OFF_LINEAR_MEM_LEN);
    let mem_limit = |b: &mut FunctionBuilder<'_>, w_minus_1: i64| {
        let under = b
            .ins()
            .icmp_imm(IntCC::UnsignedLessThan, mem_len, w_minus_1);
        let sub = b.ins().iadd_imm(mem_len, -(w_minus_1));
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().select(under, zero, sub)
    };
    let mem_limit2 = mem_limit(&mut builder, 1);
    let mem_limit4 = mem_limit(&mut builder, 3);
    let mem_limit8 = mem_limit(&mut builder, 7);
    let code_table_base = lazy_ctx.map(|(ptr, _)| builder.ins().iconst(types::I64, ptr as i64));
    let mut env_cache = Vec::with_capacity(ir_func.env_len as usize);
    for slot in 0..ir_func.env_len {
        env_cache.push(builder.ins().load(
            types::I64,
            readonly,
            env_val,
            (slot * 8) as i32,
        ));
    }

    enum LoopSetup {
        None,
        Single(cranelift_codegen::ir::Block),
        Dual {
            raw: cranelift_codegen::ir::Block,
            boxed: cranelift_codegen::ir::Block,
            param_raw: Vec<bool>,
            invariants: Vec<Option<IntRange>>,
        },
    }
    // Z-combinator self-loop header, filled by the `Closure` arm below when
    // this closure is the body of a 1-node self-passing wrapper.
    let mut zloop_hdr: Option<(cranelift_codegen::ir::Block, cranelift_codegen::ir::Value)> =
        None;
    let loop_setup = match ir_func.kind {
        FuncKind::Closure => {
            // When this closure is the body of `lam self ->
            // MakeClosure(self, [self])`, route the body through a loop
            // header: one entry guard checks bottom `Env(0)` is that
            // wrapper, and tail `Apply(Apply(Env(0), Env(0)), next)` sites
            // jump back instead of allocating + indirect-calling. On guard
            // mismatch the body runs unchanged (the slow path applies).
            let wrapper = match ir_func.param {
                Some(_) if ir_func.env_len >= 1 => summaries
                    .and_then(|s| {
                        s.zloop_wrapper_for.get(ir_func.id as usize).copied().flatten()
                    })
                    .or_else(|| {
                        inline_module.and_then(|m| iranges::zloop_wrapper_for_body(m, ir_func.id))
                    }),
                _ => None,
            };
            match (ir_func.param, wrapper) {
                (Some(param_id), Some(wrapper_id)) => {
                    let hdr = builder.create_block();
                    builder.append_block_param(hdr, types::I64);
                    let env0 = env_cache[0];
                    let tag = builder.ins().band_imm(env0, TAG_MASK as i64);
                    let is_closure =
                        builder.ins().icmp_imm(IntCC::Equal, tag, TAG_CLOSURE as i64);
                    // Branch on the tag FIRST: `Env(0)` may hold a tagged
                    // fixnum (or any non-closure), which must never be
                    // dereferenced as a heap pointer. Only the proven-closure
                    // arm loads `ClosureObj` metadata and compares it against
                    // the wrapper's header word (`func_id << 32 | env_len`,
                    // with `env_len == 0` for the 1-node self-passing
                    // wrapper). The merge block holds the 1-bit verdict.
                    let matched_blk = builder.create_block();
                    let mismatched_blk = builder.create_block();
                    let guard_merge = builder.create_block();
                    builder.append_block_param(guard_merge, types::I8);
                    builder
                        .ins()
                        .brif(is_closure, matched_blk, &[], mismatched_blk, &[]);
                    builder.switch_to_block(matched_blk);
                    builder.seal_block(matched_blk);
                    let obj = builder.ins().iadd_imm(env0, -(TAG_CLOSURE as i64));
                    let meta = builder.ins().load(types::I64, MemFlags::trusted(), obj, 8);
                    let want =
                        builder.ins().iconst(types::I64, ((wrapper_id as i64) << 32) | 0);
                    let meta_ok = builder.ins().icmp(IntCC::Equal, meta, want);
                    builder.ins().jump(guard_merge, &[BlockArg::Value(meta_ok)]);
                    builder.switch_to_block(mismatched_blk);
                    builder.seal_block(mismatched_blk);
                    let zero = builder.ins().iconst(types::I8, 0);
                    builder.ins().jump(guard_merge, &[BlockArg::Value(zero)]);
                    builder.switch_to_block(guard_merge);
                    builder.seal_block(guard_merge);
                    let is_zloop = builder.block_params(guard_merge)[0];
                    let arg = builder.block_params(entry_block)[2];
                    builder.ins().jump(hdr, &[BlockArg::Value(arg)]);
                    builder.switch_to_block(hdr);
                    let p = builder.block_params(hdr)[0];
                    builder.def_var(locals[param_id as usize], p);
                    zloop_hdr = Some((hdr, is_zloop));
                }
                (Some(param_id), None) => {
                    let arg = builder.block_params(entry_block)[2];
                    builder.def_var(locals[param_id as usize], arg);
                }
                _ => {}
            }
            LoopSetup::None
        }
        FuncKind::CaseTarget(arity) => {
            let fields_ptr = builder.block_params(entry_block)[2];
            let flags = MemFlags::trusted();
            for j in 0..arity {
                let f = builder.ins().load(types::I64, flags, fields_ptr, (j * 8) as i32);
                builder.def_var(locals[j], f);
            }
            LoopSetup::None
        }
        FuncKind::Loop(arity) => {
            let invariants = iranges::loop_invariants(ir_func, arity, constants);
            if !invariants.iter().any(Option::is_some) {
                let init_vals: Vec<BlockArg> = (0..arity)
                    .map(|j| BlockArg::Value(builder.block_params(entry_block)[2 + j]))
                    .collect();
                let lh = builder.create_block();
                for _ in 0..arity {
                    builder.append_block_param(lh, types::I64);
                }
                builder.ins().jump(lh, &init_vals);
                builder.switch_to_block(lh);
                for j in 0..arity {
                    let p = builder.block_params(lh)[j];
                    builder.def_var(locals[j], p);
                }
                LoopSetup::Single(lh)
            } else {
                // Dual-loop: a branchless raw-i64 fast loop plus a fully
                // boxed fallback loop. Entry guards establish the raw facts;
                // every backedge preserves them by construction of the
                // greatest-fixed-point invariants.
                let param_raw: Vec<bool> =
                    invariants.iter().map(Option::is_some).collect();
                let raw_h = builder.create_block();
                let boxed_h = builder.create_block();
                for _ in 0..arity {
                    builder.append_block_param(raw_h, types::I64);
                    builder.append_block_param(boxed_h, types::I64);
                }
                let tagged: Vec<cranelift_codegen::ir::Value> = (0..arity)
                    .map(|j| builder.block_params(entry_block)[2 + j])
                    .collect();
                let tagged_args: Vec<BlockArg> =
                    tagged.iter().map(|&t| BlockArg::Value(t)).collect();
                // Entry guards, emitted inline in the entry block: any raw
                // param that is not a fixnum in its invariant range diverts
                // to the boxed loop with the original tagged values.
                let mut raws: Vec<Option<cranelift_codegen::ir::Value>> =
                    vec![None; arity];
                for (j, inv) in invariants.iter().enumerate() {
                    let Some(inv) = inv else { continue };
                    let t = tagged[j];
                    let is_odd = builder.ins().band_imm(t, 1);
                    let is_fix = builder.ins().icmp_imm(IntCC::Equal, is_odd, 0);
                    let raw = builder.ins().sshr_imm(t, 1);
                    let in_lo =
                        builder.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, raw, inv.lo);
                    let in_hi =
                        builder.ins().icmp_imm(IntCC::SignedLessThanOrEqual, raw, inv.hi);
                    let ok0 = builder.ins().band(is_fix, in_lo);
                    let ok = builder.ins().band(ok0, in_hi);
                    let cont = builder.create_block();
                    builder.ins().brif(ok, cont, &[], boxed_h, &tagged_args);
                    builder.switch_to_block(cont);
                    builder.seal_block(cont);
                    raws[j] = Some(raw);
                }
                let mixed: Vec<BlockArg> = tagged
                    .iter()
                    .enumerate()
                    .map(|(j, &t)| {
                        BlockArg::Value(raws[j].unwrap_or(t))
                    })
                    .collect();
                builder.ins().jump(raw_h, &mixed);
                builder.switch_to_block(raw_h);
                for j in 0..arity {
                    let p = builder.block_params(raw_h)[j];
                    builder.def_var(locals[j], p);
                }
                LoopSetup::Dual {
                    raw: raw_h,
                    boxed: boxed_h,
                    param_raw,
                    invariants,
                }
            }
        }
        FuncKind::Entry | FuncKind::Delay => LoopSetup::None,
    };

    let (loop_single, loop_raw, loop_boxed, loop_param_raw, init_ranges, in_raw_loop) =
        match &loop_setup {
            LoopSetup::None => (None, None, None, Vec::new(), vec![None; ir_func.num_locals as usize], false),
            LoopSetup::Single(lh) => (
                Some(*lh),
                None,
                None,
                Vec::new(),
                vec![None; ir_func.num_locals as usize],
                false,
            ),
            LoopSetup::Dual {
                raw,
                boxed,
                param_raw,
                invariants,
            } => {
                let mut ranges = vec![None; ir_func.num_locals as usize];
                for (j, inv) in invariants.iter().enumerate() {
                    ranges[j] = *inv;
                }
                (None, Some(*raw), Some(*boxed), param_raw.clone(), ranges, true)
            }
        };

    // Interprocedural `Env` facts: the joined capture range of every
    // creation site, or unknown when any site is unknown (fail closed).
    let env_ranges = summaries
        .and_then(|s| s.fn_env_ranges.get(ir_func.id as usize).cloned())
        .unwrap_or_else(|| vec![None; ir_func.env_len as usize]);
    let local_delay_func = vec![None; init_ranges.len()];
    let local_add_origin = vec![None; init_ranges.len()];
    let n_locals = init_ranges.len();
    let n_env = env_ranges.len();
    let is_loop_fn = zloop_hdr.is_some() || loop_single.is_some() || loop_raw.is_some();
    let mut fc = FnCompiler {
        b: builder,
        isa,
        current_func_id: ir_func.id,
        ctx_val,
        env_val,
        locals,
        track_budget,
        pending_steps: 0,
        lazy_ctx,
        constants,
        local_ranges: init_ranges,
        local_delay_func,
        local_add_origin,
        env_ranges,
        flow_raw: vec![None; n_locals],
        flow_rng: vec![None; n_locals],
        flow_env_raw: vec![None; n_env],
        flow_env_rng: vec![None; n_env],
        env_cache,
        mem_base,
        mem_len,
        mem_limit2,
        mem_limit4,
        mem_limit8,
        compiled_addrs,
        inline_module,
        summaries,
        inline_stack: Vec::new(),
        inlined_nodes: 0,
        zloop: zloop_hdr.map(|(header, is_zloop)| ZLoop { header, is_zloop }),
        is_loop_fn,
        join_delays: Vec::new(),
        active_joins: Vec::new(),
        code_table_base,
        loop_single,
        loop_raw,
        loop_boxed,
        loop_param_raw,
        in_raw_loop,
        closure_sig_ref,
        delay_sig_ref,
        loop_sig_refs: HashMap::new(),
        internal_refs: HashMap::new(),
        internal_loop_refs: HashMap::new(),
        rt_refs: HashMap::new(),
        err_block: None,
        oob_block: None,
    };

    match loop_setup {
        LoopSetup::Dual { boxed, .. } => {
            if let Some(res) = fc.emit_expr(&ir_func.body, true) {
                fc.flush_steps();
                fc.b.ins().return_(&[res]);
            }
            if let Some(raw_h) = fc.loop_raw {
                fc.b.seal_block(raw_h);
            }
            // Boxed fallback loop, fully tagged.
            fc.b.switch_to_block(boxed);
            // Rebind loop params to the boxed (tagged) header values.
            let arity = match ir_func.kind {
                FuncKind::Loop(a) => a,
                _ => 0,
            };
            for j in 0..arity {
                let p = fc.b.block_params(boxed)[j];
                let var = fc.locals[j];
                fc.b.def_var(var, p);
            }
            // Size by live locals, not `num_locals`: the raw pass may have
            // grown both vectors with inlined-`CaseTarget` temporaries.
            fc.local_ranges = vec![None; fc.locals.len()];
            fc.local_add_origin = vec![None; fc.locals.len()];
            // The boxed re-emission is a disjoint region: raw-pass flow
            // facts (SSA values from raw-pass blocks) must not leak in.
            fc.clear_flow();
            fc.in_raw_loop = false;
            if let Some(res) = fc.emit_expr(&ir_func.body, true) {
                fc.flush_steps();
                fc.b.ins().return_(&[res]);
            }
            fc.b.seal_block(boxed);
        }
        _ => {
            if let Some(res) = fc.emit_expr(&ir_func.body, true) {
                fc.flush_steps();
                fc.b.ins().return_(&[res]);
            }
            if let Some(lh) = fc.loop_single {
                fc.b.seal_block(lh);
            }
            // The Z-loop header gains its backedge during body emission, so
            // it is sealed here like a loop header.
            if let Some(zl) = fc.zloop {
                fc.b.seal_block(zl.header);
            }
        }
    }

    fc.finish();

    if let Some(buf) = clif_dump {
        use std::fmt::Write as _;
        let _ = writeln!(buf, ";; fn{} ({:?})\n{}", ir_func.id, ir_func.kind, ctx.func.display());
    }

    let compiled = ctx
        .compile(isa, ctrl_plane)
        .map_err(|e| JitCompileError::new(format!("fn{} compile failed: {}", ir_func.id, e.inner)))?;
    let code = compiled.code_buffer().to_vec();
    let relocs = compiled.buffer.relocs().to_vec();

    let user_funcs = ctx
        .func
        .params
        .user_named_funcs()
        .values()
        .cloned()
        .collect();

    Ok(CompiledObj {
        code,
        relocs,
        user_funcs,
    })
}

/// Z-combinator self-loop state for one compiled closure: `header` is the
/// single body entry (one block param: the closure argument) and `is_zloop`
/// is the 1-bit value computed once in the entry block (bottom `Env(0)` is
/// the 1-node self-passing wrapper closure). A tail
/// `Apply(Apply(Env(0), Env(0)), next)` jumps back to `header` instead of
/// allocating a `ClosureObj` and indirect-calling through the wrapper.
#[derive(Clone, Copy)]
struct ZLoop {
    header: cranelift_codegen::ir::Block,
    is_zloop: cranelift_codegen::ir::Value,
}

/// Snapshot of the flow-sensitive fixnum facts (see `FnCompiler::flow_raw`),
/// for save/restore across mutually exclusive branches.
#[derive(Clone, Default)]
struct FlowSnap {
    local_raw: Vec<Option<cranelift_codegen::ir::Value>>,
    local_rng: Vec<Option<IntRange>>,
    env_raw: Vec<Option<cranelift_codegen::ir::Value>>,
    env_rng: Vec<Option<IntRange>>,
}

/// One non-escaping `MakeDelay` join point: `Force` of `bottom_local`
/// jumps to `join_blk` (created lazily on first force) instead of
/// allocating and indirect-calling a heap `DelayObj`. `env_map` names the
/// already-resolved caller slots for the target's `Env`, with matching
/// caller-proven `env_ranges`.
struct JoinDelay {
    bottom_local: LocalId,
    env_map: Vec<VarRef>,
    env_ranges: Vec<Option<IntRange>>,
    join_blk: Option<cranelift_codegen::ir::Block>,
    used: bool,
}

struct FnCompiler<'a> {
    b: FunctionBuilder<'a>,
    isa: &'a dyn TargetIsa,
    current_func_id: FuncId,
    ctx_val: cranelift_codegen::ir::Value,
    env_val: cranelift_codegen::ir::Value,
    locals: Vec<Variable>,
    track_budget: bool,
    pending_steps: i64,
    lazy_ctx: Option<(usize, usize)>,
    constants: &'a [Constant],
    /// Proven raw-i64 facts per local: `Some` means the Cranelift variable
    /// currently holds an UNBOXED fixnum payload (tagged ABI uses must
    /// re-tag with `ishl 1`); `None` means it holds a tagged `Val`.
    local_ranges: Vec<Option<IntRange>>,
    /// Delay function per local, for interprocedural return facts: set when
    /// a `Let` binds a `MakeDelay`, so `Force` of that local proves the
    /// target's return range (parallel to `local_ranges`).
    local_delay_func: Vec<Option<FuncId>>,
    /// Add-origin per local, for one-hop flow propagation: set when a
    /// `Let` binds `local = Var(v) + k` (constant `|k| <= 2^32`), recording
    /// the bottom-scope `v` and `k`. A dominating successful memory access
    /// on `local + k'` then also proves `v` (see `learn_insert`).
    local_add_origin: Vec<Option<(VarRef, i64)>>,
    /// Proven facts per bottom-scope `Env` slot, seeded from the module
    /// summaries (joined capture ranges across creation sites).
    env_ranges: Vec<Option<IntRange>>,
    /// Flow-sensitive dominating fixnum facts: after a tagged `MemLoad*` /
    /// `MemStore*` succeeds on address `Var(v)` or `AddInteger(Var(v), k)`,
    /// `v` is proven to be a fixnum (guest linear memory lives below 2^48,
    /// and `|k| <= 2^32` keeps `v` strictly inside the fixnum range), with
    /// its raw payload already computed in a dominating block. Indexed by
    /// bottom-scope `LocalId` / `Env` slot. Scoped to the straight-line
    /// path: saved/restored across every mutually exclusive branch, and
    /// only pre-`Let` (dominating) facts are restored on shared join-block
    /// entry, so a fact learned on one path never leaks to another.
    flow_raw: Vec<Option<cranelift_codegen::ir::Value>>,
    flow_rng: Vec<Option<IntRange>>,
    flow_env_raw: Vec<Option<cranelift_codegen::ir::Value>>,
    flow_env_rng: Vec<Option<IntRange>>,
    /// Cached SSA values of immutable `env` slot loads defined in `entry_block`
    /// so they dominate every block in the function (DCE drops unused ones).
    env_cache: Vec<cranelift_codegen::ir::Value>,
    /// Linear-memory base/len hoisted to SSA values at function entry.
    mem_base: cranelift_codegen::ir::Value,
    mem_len: cranelift_codegen::ir::Value,
    /// Hoisted `usub_sat(mem_len, W - 1)` exclusive-upper-bounds for
    /// widths 2/4/8, so every `MemLoad*`/`MemStore*` needs only a single
    /// `icmp Ult raw, limit` (width 1 compares against `mem_len` itself).
    mem_limit2: cranelift_codegen::ir::Value,
    mem_limit4: cranelift_codegen::ir::Value,
    mem_limit8: cranelift_codegen::ir::Value,
    /// Single (fully tagged) loop header, when no invariant is proven.
    loop_single: Option<cranelift_codegen::ir::Block>,
    /// Dual-loop headers: raw (unboxed params) and boxed (tagged params).
    loop_raw: Option<cranelift_codegen::ir::Block>,
    loop_boxed: Option<cranelift_codegen::ir::Block>,
    /// Per-param representation expected by the loop headers.
    loop_param_raw: Vec<bool>,
    /// Whether the body version currently being emitted is the raw one.
    in_raw_loop: bool,
    /// Snapshot of lazy-compiled addresses (`None` on the eager path, which
    /// uses direct calls everywhere): a non-zero entry means the callee is
    /// already compiled and its `code_table` slot can be loaded without the
    /// null-check + lazy-compile cold block.
    compiled_addrs: Option<&'a [usize]>,
    /// Owning module for single-use `Case.direct` inlining (`None` disables
    /// inlining and keeps every direct call). Borrowed from the same module
    /// the current function was lowered from.
    inline_module: Option<&'a IrModule>,
    /// Interprocedural range summaries for the owning module (`None` on
    /// paths that compile without them; all range flow then stays local).
    summaries: Option<&'a ModuleSummaries>,
    /// Active inlined `CaseTarget` frames (innermost last). Empty on the
    /// fast path; depth-bounded by `ir_inline::MAX_INLINE_DEPTH`.
    inline_stack: Vec<InlineFrame>,
    /// Total IR nodes inlined into the current function; bounded by
    /// `ir_inline::MAX_INLINE_GROWTH` so one dispatch function cannot bloat
    /// unboundedly.
    inlined_nodes: usize,
    /// Z-combinator self-loop state (`None` unless this closure is the body
    /// of a 1-node self-passing wrapper): tail self-calls jump to the
    /// header instead of allocating and indirect-calling.
    zloop: Option<ZLoop>,
    /// Whether this function is a loop function (`zloop`, `loop_single`,
    /// or `loop_raw` at entry), fixed once at function entry. Selects the
    /// `MakeDelay` join budget for the whole function — including inside
    /// join blocks, where `loop_single`/`loop_raw` are temporarily taken —
    /// so a dependent delay approved with the parent's cap can never be
    /// re-judged under a smaller one.
    is_loop_fn: bool,
    /// Active non-escaping `MakeDelay` join points (innermost last):
    /// `Force` of a registered local jumps to its shared join block
    /// instead of indirect-calling a heap `DelayObj`.
    join_delays: Vec<JoinDelay>,
    /// Delay functions currently being emitted into join blocks (cycle
    /// guard: a delay body forcing itself stays on the heap path).
    active_joins: Vec<FuncId>,
    /// Hoisted `code_table` base for lazy callees: one entry-block `iconst`
    /// instead of a 4-instruction 64-bit materialization per call site.
    code_table_base: Option<cranelift_codegen::ir::Value>,
    closure_sig_ref: SigRef,
    delay_sig_ref: SigRef,
    loop_sig_refs: HashMap<usize, SigRef>,
    internal_refs: HashMap<FuncId, FuncRef>,
    internal_loop_refs: HashMap<FuncId, FuncRef>,
    rt_refs: HashMap<RtHelper, FuncRef>,
    err_block: Option<cranelift_codegen::ir::Block>,
    oob_block: Option<cranelift_codegen::ir::Block>,
}

impl<'a> FnCompiler<'a> {
    #[inline]
    fn add_steps(&mut self, steps: i64) {
        if self.track_budget {
            self.pending_steps += steps;
        }
    }

    #[inline]
    fn take_steps(&mut self) -> i64 {
        let s = self.pending_steps;
        self.pending_steps = 0;
        s
    }

    #[inline]
    fn flush_steps(&mut self) {
        if self.track_budget && self.pending_steps > 0 {
            let s = self.take_steps();
            self.emit_charge_budget(s * cost::STEP_CPU, s * cost::STEP_MEM);
        }
    }
    fn finish(mut self) {
        if let Some(blk) = self.err_block {
            self.b.switch_to_block(blk);
            self.b.seal_block(blk);
            let err_val = self.b.ins().iconst(types::I64, VAL_ERR as i64);
            self.b.ins().return_(&[err_val]);
        }
        if let Some(blk) = self.oob_block {
            self.b.switch_to_block(blk);
            self.b.seal_block(blk);
            let fref = self.rt_ref(RtHelper::OutOfBudget, 1, true);
            let call = self.b.ins().call(fref, &[self.ctx_val]);
            let res = self.b.inst_results(call)[0];
            self.b.ins().return_(&[res]);
        }
        self.b.finalize();
    }

    fn err_ret_block(&mut self) -> cranelift_codegen::ir::Block {
        if let Some(blk) = self.err_block {
            blk
        } else {
            let blk = self.b.create_block();
            self.err_block = Some(blk);
            blk
        }
    }

    fn out_of_budget_block(&mut self) -> cranelift_codegen::ir::Block {
        if let Some(blk) = self.oob_block {
            blk
        } else {
            let blk = self.b.create_block();
            self.oob_block = Some(blk);
            blk
        }
    }

    fn loop_sig_ref(&mut self, arity: usize) -> SigRef {
        if let Some(&s) = self.loop_sig_refs.get(&arity) {
            return s;
        }
        let s = self.b.func.import_signature(make_loop_sig(arity));
        self.loop_sig_refs.insert(arity, s);
        s
    }

    fn internal_loop_ref(&mut self, func_id: FuncId, arity: usize) -> FuncRef {
        if let Some(&fref) = self.internal_loop_refs.get(&func_id) {
            return fref;
        }
        let uref = self.b.func.declare_imported_user_function(UserExternalName {
            namespace: 0,
            index: func_id,
        });
        let sig = self.loop_sig_ref(arity);
        let fref = self.b.func.import_function(ExtFuncData {
            name: ExternalName::user(uref),
            signature: sig,
            colocated: false,
        });
        self.internal_loop_refs.insert(func_id, fref);
        fref
    }

    /// Hoisted `code_table` base defined in `entry_block` (dominates all uses).
    fn emit_code_table_base(&mut self) -> cranelift_codegen::ir::Value {
        self.code_table_base.expect("lazy code table")
    }

    fn emit_code_slot(&mut self, func_id: FuncId) -> cranelift_codegen::ir::Value {
        let base = self.emit_code_table_base();
        let slot_ptr = self
            .b
            .ins()
            .iadd_imm(base, (func_id as i64) * std::mem::size_of::<usize>() as i64);
        self.b
            .ins()
            .load(types::I64, MemFlags::trusted(), slot_ptr, 0)
    }

    fn emit_closure_code_ptr(&mut self, func_id: FuncId, is_closure: bool) -> cranelift_codegen::ir::Value {
        if self.lazy_ctx.is_some() {
            self.emit_code_slot(func_id)
        } else {
            let fref = self.internal_func_ref(func_id, is_closure);
            self.b.ins().func_addr(types::I64, fref)
        }
    }

    fn emit_env_alloc(&mut self, captures: &[VarRef]) -> cranelift_codegen::ir::Value {
        if captures.is_empty() {
            return self.b.ins().iconst(types::I64, 0);
        }
        let cap_vals: Vec<_> = captures.iter().map(|c| self.emit_var_ref(*c)).collect();
        let ep = self.emit_bump_alloc(cap_vals.len() * 8);
        let flags = MemFlags::trusted();
        for (idx, cv) in cap_vals.into_iter().enumerate() {
            self.b.ins().store(flags, cv, ep, (idx * 8) as i32);
        }
        ep
    }

    fn emit_call_func(
        &mut self,
        func_id: FuncId,
        sig_ref: SigRef,
        is_closure_3arg: Option<bool>,
        loop_arity: Option<usize>,
        args: &[cranelift_codegen::ir::Value],
        in_tail: bool,
        guaranteed_compiled: bool,
    ) -> Option<cranelift_codegen::ir::Value> {
        if let Some((_, inner_ptr)) = self.lazy_ctx {
            let loaded_fn = self.emit_code_slot(func_id);
            let fn_ptr = if guaranteed_compiled {
                loaded_fn
            } else {
                let is_null = self.b.ins().icmp_imm(IntCC::Equal, loaded_fn, 0);
                let compile_blk = self.b.create_block();
                self.b.set_cold_block(compile_blk);
                let ready_blk = self.b.create_block();
                self.b.append_block_param(ready_blk, types::I64);
                self.b
                    .ins()
                    .brif(is_null, compile_blk, &[], ready_blk, &[BlockArg::Value(loaded_fn)]);

                self.b.switch_to_block(compile_blk);
                self.b.seal_block(compile_blk);
                let lazy_ref = self.rt_ref(RtHelper::LazyCompile, 2, true);
                let inner_v = self.b.ins().iconst(types::I64, inner_ptr as i64);
                let fid_v = self.b.ins().iconst(types::I64, func_id as i64);
                let c = self.b.ins().call(lazy_ref, &[inner_v, fid_v]);
                let compiled_fn = self.b.inst_results(c)[0];
                self.b
                    .ins()
                    .jump(ready_blk, &[BlockArg::Value(compiled_fn)]);

                self.b.switch_to_block(ready_blk);
                self.b.seal_block(ready_blk);
                self.b.block_params(ready_blk)[0]
            };
            if in_tail {
                self.b.ins().return_call_indirect(sig_ref, fn_ptr, args);
                None
            } else {
                let call = self.b.ins().call_indirect(sig_ref, fn_ptr, args);
                let res = self.b.inst_results(call)[0];
                self.emit_err_check(res);
                Some(res)
            }
        } else {
            let fref = if let Some(arity) = loop_arity {
                self.internal_loop_ref(func_id, arity)
            } else {
                self.internal_func_ref(func_id, is_closure_3arg.unwrap_or(true))
            };
            if in_tail {
                self.b.ins().return_call(fref, args);
                None
            } else {
                let call = self.b.ins().call(fref, args);
                let res = self.b.inst_results(call)[0];
                self.emit_err_check(res);
                Some(res)
            }
        }
    }

    fn internal_func_ref(&mut self, func_id: FuncId, is_closure: bool) -> FuncRef {
        if let Some(&fref) = self.internal_refs.get(&func_id) {
            return fref;
        }
        let uref = self.b.func.declare_imported_user_function(UserExternalName {
            namespace: 0,
            index: func_id,
        });
        let sig = if is_closure {
            self.closure_sig_ref
        } else {
            self.delay_sig_ref
        };
        let fref = self.b.func.import_function(ExtFuncData {
            name: ExternalName::user(uref),
            signature: sig,
            colocated: false,
        });
        self.internal_refs.insert(func_id, fref);
        fref
    }

    fn rt_ref(&mut self, helper: RtHelper, nparams: usize, has_ret: bool) -> FuncRef {
        if let Some(&fref) = self.rt_refs.get(&helper) {
            return fref;
        }
        let uref = self.b.func.declare_imported_user_function(UserExternalName {
            namespace: 1,
            index: helper as u32,
        });
        let sig = self.b.func.import_signature(make_c_sig(self.isa, nparams, has_ret));
        let fref = self.b.func.import_function(ExtFuncData {
            name: ExternalName::user(uref),
            signature: sig,
            colocated: false,
        });
        self.rt_refs.insert(helper, fref);
        fref
    }

    fn emit_err_check(&mut self, val: cranelift_codegen::ir::Value) {
        let is_err = self.b.ins().icmp_imm(IntCC::Equal, val, VAL_ERR as i64);
        let err_blk = self.err_ret_block();
        let ok_blk = self.b.create_block();
        self.b.ins().brif(is_err, err_blk, &[], ok_blk, &[]);
        self.b.switch_to_block(ok_blk);
        self.b.seal_block(ok_blk);
    }

    fn emit_charge_budget(&mut self, cpu: i64, mem: i64) {
        if !self.track_budget || (cpu == 0 && mem == 0) {
            return;
        }
        let flags = MemFlags::trusted();
        let cpu_rem = self.b.ins().load(types::I64, flags, self.ctx_val, CTX_OFF_CPU_BUDGET);
        let new_cpu = self.b.ins().iadd_imm(cpu_rem, -cpu);
        self.b.ins().store(flags, new_cpu, self.ctx_val, CTX_OFF_CPU_BUDGET);

        let mem_rem = self.b.ins().load(types::I64, flags, self.ctx_val, CTX_OFF_MEM_BUDGET);
        let new_mem = self.b.ins().iadd_imm(mem_rem, -mem);
        self.b.ins().store(flags, new_mem, self.ctx_val, CTX_OFF_MEM_BUDGET);

        let cpu_neg = self.b.ins().icmp_imm(IntCC::SignedLessThan, new_cpu, 0);
        let mem_neg = self.b.ins().icmp_imm(IntCC::SignedLessThan, new_mem, 0);
        let oob = self.b.ins().bor(cpu_neg, mem_neg);
        let oob_blk = self.out_of_budget_block();
        let ok_blk = self.b.create_block();
        self.b.ins().brif(oob, oob_blk, &[], ok_blk, &[]);
        self.b.switch_to_block(ok_blk);
        self.b.seal_block(ok_blk);
    }

    fn emit_bump_alloc(&mut self, bytes: usize) -> cranelift_codegen::ir::Value {
        let aligned = ((bytes + 7) & !7) as i64;
        let flags = MemFlags::trusted();
        let ptr = self.b.ins().load(types::I64, flags, self.ctx_val, CTX_OFF_BUMP_PTR);
        let end = self.b.ins().load(types::I64, flags, self.ctx_val, CTX_OFF_BUMP_END);
        let next = self.b.ins().iadd_imm(ptr, aligned);
        let fits = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, next, end);

        let fast_blk = self.b.create_block();
        let slow_blk = self.b.create_block();
        self.b.set_cold_block(slow_blk);
        let merge_blk = self.b.create_block();
        self.b.append_block_param(merge_blk, types::I64);

        self.b.ins().brif(fits, fast_blk, &[], slow_blk, &[]);

        self.b.switch_to_block(fast_blk);
        self.b.seal_block(fast_blk);
        self.b.ins().store(flags, next, self.ctx_val, CTX_OFF_BUMP_PTR);
        self.b.ins().jump(merge_blk, &[BlockArg::Value(ptr)]);

        self.b.switch_to_block(slow_blk);
        self.b.seal_block(slow_blk);
        let alloc_ref = self.rt_ref(RtHelper::AllocSlow, 2, true);
        let bytes_val = self.b.ins().iconst(types::I64, aligned);
        let call = self.b.ins().call(alloc_ref, &[self.ctx_val, bytes_val]);
        let slow_ptr = self.b.inst_results(call)[0];
        self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_ptr)]);

        self.b.switch_to_block(merge_blk);
        self.b.seal_block(merge_blk);
        self.b.block_params(merge_blk)[0]
    }

    /// Map an IR-scope `LocalId` through the innermost active inline
    /// frame. Outside inlining this is the identity.
    #[inline]
    fn map_local(&self, id: LocalId) -> LocalId {
        self.inline_stack
            .last()
            .and_then(|f| f.local_map.get(id as usize).copied())
            .unwrap_or(id)
    }

    /// Resolve a `VarRef` from the current emission scope to bottom-scope
    /// (real caller) slots. Inside an inlined body this threads through the
    /// innermost frame; frame `env_map` entries are pre-resolved at push
    /// time, so one step suffices.
    #[inline]
    fn resolve_var(&self, v: VarRef) -> VarRef {
        match v {
            VarRef::Local(id) => VarRef::Local(self.map_local(id)),
            VarRef::Env(slot) => self
                .inline_stack
                .last()
                .and_then(|f| f.env_map.get(slot as usize).copied())
                .unwrap_or(VarRef::Env(slot)),
        }
    }

    fn emit_var_ref(&mut self, v: VarRef) -> cranelift_codegen::ir::Value {
        match self.resolve_var(v) {
            // A proven local holds a raw payload; the tagged ABI re-tags it.
            VarRef::Local(id) if self.local_ranges[id as usize].is_some() => {
                let raw = self.b.use_var(self.locals[id as usize]);
                self.b.ins().ishl_imm(raw, 1)
            }
            VarRef::Local(id) => self.b.use_var(self.locals[id as usize]),
            VarRef::Env(slot) => {
                // `env` is immutable and preloaded in `entry_block` (dominates
                // all uses; `notrap + readonly` lets Cranelift DCE unused slots).
                if let Some(&cached) = self.env_cache.get(slot as usize) {
                    return cached;
                }
                let flags = MemFlags::trusted().with_readonly();
                self.b
                    .ins()
                    .load(types::I64, flags, self.env_val, (slot * 8) as i32)
            }
        }
    }

    fn emit_const_tagged(&mut self, id: ConstId) -> cranelift_codegen::ir::Value {
        self.add_steps(1);
        let fref = self.rt_ref(RtHelper::Const, 2, true);
        let idx_v = self.b.ins().iconst(types::I64, id as i64);
        let call = self.b.ins().call(fref, &[self.ctx_val, idx_v]);
        self.b.inst_results(call)[0]
    }

    /// Proven fact for one `VarRef` in the current emission scope: callee
    /// `Env` slots read the inlined frame's facts, bottom-scope slots read
    /// the function's own (summary-seeded) facts. Flow-sensitive facts
    /// learned on the dominating straight-line path fill the remaining gaps.
    #[inline]
    fn range_of_varref(&self, v: VarRef) -> Option<IntRange> {
        let primary = match (self.inline_stack.last(), v) {
            (Some(frame), VarRef::Local(i)) => frame
                .local_map
                .get(i as usize)
                .and_then(|m| self.local_ranges.get(*m as usize).copied().flatten()),
            (Some(frame), VarRef::Env(s)) => {
                frame.env_ranges.get(s as usize).copied().flatten()
            }
            (None, VarRef::Local(i)) => {
                self.local_ranges.get(i as usize).copied().flatten()
            }
            (None, VarRef::Env(s)) => self.env_ranges.get(s as usize).copied().flatten(),
        };
        primary.or_else(|| self.flow_range_of(v))
    }

    /// Flow-sensitive fact for one `VarRef`, resolved to bottom-scope slots.
    /// `Some` only when a dominating `MemLoad*`/`MemStore*` on this exact
    /// variable (or a small constant displacement of it) already proved it a
    /// fixnum on the current straight-line path.
    #[inline]
    fn flow_range_of(&self, v: VarRef) -> Option<IntRange> {
        self.flow_bottom_range(self.resolve_var(v))
    }

    /// Flow-sensitive fact for an already bottom-scope `VarRef`.
    #[inline]
    fn flow_bottom_range(&self, bottom: VarRef) -> Option<IntRange> {
        match bottom {
            VarRef::Local(id) => self.flow_rng.get(id as usize).copied().flatten(),
            VarRef::Env(s) => self.flow_env_rng.get(s as usize).copied().flatten(),
        }
    }

    /// Whether any flow-sensitive fact is currently live (when none is,
    /// range analysis uses the zero-copy fast path).
    #[inline]
    fn flow_is_live(&self) -> bool {
        self.flow_rng.iter().any(Option::is_some)
            || self.flow_env_rng.iter().any(Option::is_some)
    }

    /// Snapshot of the flow-sensitive facts, for save/restore across
    /// mutually exclusive branches. Facts learned inside one branch must
    /// never leak into a sibling branch or the merge point.
    fn save_flow(&self) -> FlowSnap {
        FlowSnap {
            local_raw: self.flow_raw.clone(),
            local_rng: self.flow_rng.clone(),
            env_raw: self.flow_env_raw.clone(),
            env_rng: self.flow_env_rng.clone(),
        }
    }

    fn restore_flow(&mut self, snap: &FlowSnap) {
        self.flow_raw.clone_from(&snap.local_raw);
        self.flow_rng.clone_from(&snap.local_rng);
        self.flow_env_raw.clone_from(&snap.env_raw);
        self.flow_env_rng.clone_from(&snap.env_rng);
    }

    /// Drop every flow-sensitive fact. Used on disjoint re-emissions of
    /// the same IR (dual-loop boxed pass); shared join-block entry instead
    /// restores only the dominating pre-`Let` facts.
    fn clear_flow(&mut self) {
        for slot in self.flow_raw.iter_mut() {
            *slot = None;
        }
        for slot in self.flow_rng.iter_mut() {
            *slot = None;
        }
        for slot in self.flow_env_raw.iter_mut() {
            *slot = None;
        }
        for slot in self.flow_env_rng.iter_mut() {
            *slot = None;
        }
    }

    /// Record a dominating fixnum proof for the base variable of a memory
    /// address that just accessed memory successfully: success (no trap)
    /// proves the address is a fixnum in `[0, 2^48)`, which pins
    /// * `Var(v)` to `IntRange { lo: 0, hi: 1 << 48 }`, and
    /// * `AddInteger(Var(v), k)` / `AddInteger(k, Var(v))` with
    ///   `|k| <= 2^32` to `IntRange { lo: -k, hi: (1 << 48) - k }`
    ///   (if `v + k ∈ [0, 2^48]` and `|k| <= 2^32`, then `v` is a fixnum —
    ///   the sum can only be in bounds when `v` itself is one).
    /// The raw payload is derived from the already-computed tagged address
    /// (valid in the block after the access merges) and dominates every
    /// later straight-line use. Anything else leaves the tables untouched.
    fn learn_mem_addr(&mut self, addr_expr: &IrExpr, tagged_addr: cranelift_codegen::ir::Value) {
        let Some((base, k)) = Self::mem_addr_base(addr_expr) else {
            return;
        };
        let raw_sum = self.b.ins().sshr_imm(tagged_addr, 1);
        self.learn_insert(base, k, raw_sum);
    }

    /// Raw-address variant of [`FnCompiler::learn_mem_addr`]: `raw_addr` is
    /// the already-untagged address payload (proven fast path), so the base
    /// payload is `raw_addr - k` with no extra shift.
    fn learn_mem_addr_raw(&mut self, addr_expr: &IrExpr, raw_addr: cranelift_codegen::ir::Value) {
        let Some((base, k)) = Self::mem_addr_base(addr_expr) else {
            return;
        };
        self.learn_insert(base, k, raw_addr);
    }

    /// Split a memory address expression into its base variable and constant
    /// displacement: `Var(v)` gives `(v, 0)`, `AddInteger(Var(v), k)` (either
    /// order, through `AddSteps`) gives `(v, k)` when `|k| <= 2^32`.
    fn mem_addr_base(addr_expr: &IrExpr) -> Option<(VarRef, i64)> {
        const KMAX: i64 = 1i64 << 32;
        fn strip(mut e: &IrExpr) -> &IrExpr {
            while let IrExpr::AddSteps { inner, .. } = e {
                e = inner;
            }
            e
        }
        match strip(addr_expr) {
            IrExpr::Var(v) => Some((*v, 0)),
            IrExpr::SaturatedBuiltin { builtin, args, .. }
                if matches!(builtin, Builtin::AddInteger) && args.len() == 2 =>
            {
                let (l, r) = (strip(&args[0]), strip(&args[1]));
                match (l, r) {
                    (IrExpr::Var(v), IrExpr::Fixnum(k))
                    | (IrExpr::Fixnum(k), IrExpr::Var(v)) => {
                        if k.abs() > KMAX {
                            return None;
                        }
                        Some((*v, *k))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Shared insert for both learn variants: `raw_sum` is the raw address
    /// payload valid at the insert point; the raw base is `raw_sum - k`.
    /// Also propagates one hop through a `Let local = orig + k1` add-origin
    /// (see `local_add_origin`): a successful access at `local + k` proves
    /// `orig + (k1 + k) ∈ [0, 2^48)`, and with `|k1 + k| <= 2^32` the origin
    /// is a fixnum with raw payload `raw_sum - (k1 + k)`. The propagation
    /// goes through `learn_insert_bottom` directly, so it never recurses.
    fn learn_insert(
        &mut self,
        base: VarRef,
        k: i64,
        raw_sum: cranelift_codegen::ir::Value,
    ) {
        let bottom = self.resolve_var(base);
        self.learn_insert_bottom(bottom, k, raw_sum);
        if let VarRef::Local(id) = bottom {
            if let Some((orig_bottom, k1)) = self
                .local_add_origin
                .get(id as usize)
                .copied()
                .flatten()
            {
                if orig_bottom != bottom {
                    if let Some(k_total) = k1.checked_add(k) {
                        if k_total.abs() <= (1i64 << 32) {
                            self.learn_insert_bottom(orig_bottom, k_total, raw_sum);
                        }
                    }
                }
            }
        }
    }

    /// Record one bottom-scope fact: `bottom + k` has raw payload
    /// `raw_sum`, so `bottom` lies in `[-k, 2^48 - k)` with raw payload
    /// `raw_sum - k`. Never propagates further.
    fn learn_insert_bottom(
        &mut self,
        bottom: VarRef,
        k: i64,
        raw_sum: cranelift_codegen::ir::Value,
    ) {
        const LIM: i64 = 1i64 << 48;
        let range = IntRange {
            lo: -k,
            hi: LIM - k,
        };
        // Raw base = raw address - k, both computed after the merge point.
        let raw_base = if k == 0 {
            raw_sum
        } else {
            self.b.ins().iadd_imm(raw_sum, -k)
        };
        match bottom {
            VarRef::Local(id) => {
                let i = id as usize;
                if self.flow_raw.len() <= i {
                    self.flow_raw.resize(i + 1, None);
                    self.flow_rng.resize(i + 1, None);
                }
                self.flow_raw[i] = Some(raw_base);
                self.flow_rng[i] = Some(range);
            }
            VarRef::Env(s) => {
                let i = s as usize;
                if self.flow_env_raw.len() <= i {
                    self.flow_env_raw.resize(i + 1, None);
                    self.flow_env_rng.resize(i + 1, None);
                }
                self.flow_env_raw[i] = Some(raw_base);
                self.flow_env_rng[i] = Some(range);
            }
        }
    }

    /// Proven return range of a forced delay local, via the module
    /// summaries (set when the `Let` bound the `MakeDelay`).
    fn force_target_range(&self, expr: &IrExpr) -> Option<IntRange> {
        let mut cur = expr;
        while let IrExpr::AddSteps { inner, .. } = cur {
            cur = inner;
        }
        let var = match cur {
            IrExpr::Var(v) => *v,
            _ => return None,
        };
        let bottom = match self.resolve_var(var) {
            VarRef::Local(id) => id,
            // Forcing a delay held in `Env` is rare; stay unproven there.
            VarRef::Env(_) => return None,
        };
        let target = self
            .local_delay_func
            .get(bottom as usize)
            .copied()
            .flatten()?;
        self.summaries
            .and_then(|s| s.fn_ret_ranges.get(target as usize).copied().flatten())
    }

    #[inline]
    fn range_of(&mut self, e: &IrExpr) -> Option<IntRange> {
        match e {
            IrExpr::Var(v) => self.range_of_varref(*v),
            IrExpr::CallLoop { func_id, .. } | IrExpr::CallCaseTarget { func_id, .. } => self
                .summaries
                .and_then(|s| s.fn_ret_ranges.get(*func_id as usize).copied().flatten()),
            IrExpr::Force { expr } => self.force_target_range(expr),
            _ => {
                if let Some(frame) = self.inline_stack.last() {
                    // Inside an inlined `CaseTarget` (or join-block) body,
                    // `Var(Local(i))` names the *callee's* locals, while
                    // `self.local_ranges` is indexed by bottom-scope (real
                    // caller) slots. Analyze a translated view so a caller
                    // proof is never misread as a callee fact (or vice
                    // versa). `Let`s inside `e` save/restore their own slots,
                    // so no writeback is needed.
                    let mut view: Vec<Option<IntRange>> = frame
                        .local_map
                        .iter()
                        .map(|m| self.local_ranges.get(*m as usize).copied().flatten())
                        .collect();
                    if self.flow_is_live() {
                        // Overlay dominating straight-line facts: callee
                        // locals map to bottom slots; callee `Env` slots map
                        // through the frame to bottom `VarRef`s.
                        for (j, m) in frame.local_map.iter().enumerate() {
                            if view[j].is_none() {
                                view[j] = self
                                    .flow_rng
                                    .get(*m as usize)
                                    .copied()
                                    .flatten();
                            }
                        }
                        let mut env_view = frame.env_ranges.clone();
                        for (t, cap) in frame.env_map.iter().enumerate() {
                            if t < env_view.len()
                                && env_view[t].is_none()
                            {
                                env_view[t] = self.flow_bottom_range(*cap);
                            }
                        }
                        iranges::value_range(e, &mut view, &env_view, self.constants)
                    } else {
                        iranges::value_range(e, &mut view, &frame.env_ranges, self.constants)
                    }
                } else if self.flow_is_live() {
                    let mut locals = self.local_ranges.clone();
                    for (i, slot) in locals.iter_mut().enumerate() {
                        if slot.is_none() {
                            *slot = self.flow_rng.get(i).copied().flatten();
                        }
                    }
                    let mut env = self.env_ranges.clone();
                    for (s, slot) in env.iter_mut().enumerate() {
                        if slot.is_none() {
                            *slot = self.flow_env_rng.get(s).copied().flatten();
                        }
                    }
                    iranges::value_range(e, &mut locals, &env, self.constants)
                } else {
                    iranges::value_range(e, &mut self.local_ranges, &self.env_ranges, self.constants)
                }
            }
        }
    }

    /// Raw fixnum payload of an integer constant, when it is one.
    fn const_raw(&self, id: ConstId) -> Option<i64> {
        self.constants
            .get(id as usize)
            .and_then(iranges::const_range)
            .and_then(|r| (r.lo == r.hi).then_some(r.lo))
    }

    fn emit_let(
        &mut self,
        local: u32,
        rhs: &IrExpr,
        body: &IrExpr,
        steps: u32,
        in_tail: bool,
        want_raw: bool,
    ) -> Option<cranelift_codegen::ir::Value> {
        // Non-escaping `MakeDelay` join point: share one Cranelift block for
        // every tail `Force` instead of heap-allocating a `DelayObj`. Only
        // in boxed position (raw emission produces a value, while a join
        // jump leaves the block).
        if !want_raw {
            // `AddSteps` wrappers around the `MakeDelay` carry real budget
            // (the heap path charges them when evaluating `rhs`); the join
            // path never evaluates `rhs`, so it must charge them explicitly
            // (see `try_emit_delay_join`).
            let mut cur = rhs;
            let mut rhs_wrapper_steps = 0i64;
            while let IrExpr::AddSteps { steps, inner } = cur {
                rhs_wrapper_steps += *steps as i64;
                cur = inner;
            }
            if let IrExpr::MakeDelay { func_id, captures } = cur {
                if let Some(v) = self.try_emit_delay_join(
                    local,
                    *func_id,
                    captures,
                    body,
                    steps,
                    rhs_wrapper_steps,
                    in_tail,
                ) {
                    return v;
                }
            }
        }
        let r = self.range_of(rhs);
        let rhs_val = if r.is_some() {
            self.emit_raw_expr(rhs)?
        } else {
            self.emit_expr(rhs, false)?
        };
        self.add_steps(steps as i64);
        let mapped = self.map_local(local);
        self.b.def_var(self.locals[mapped as usize], rhs_val);
        let old = std::mem::replace(&mut self.local_ranges[mapped as usize], r);
        // Remember which delay a local holds so `Force` can use the
        // target's summary return range.
        let mut cur = rhs;
        while let IrExpr::AddSteps { inner, .. } = cur {
            cur = inner;
        }
        let delay_func = match cur {
            IrExpr::MakeDelay { func_id, .. } => Some(*func_id),
            _ => None,
        };
        let old_delay = std::mem::replace(
            &mut self.local_delay_func[mapped as usize],
            delay_func,
        );
        // Add-origin for one-hop flow propagation (see `learn_insert`):
        // `local = Var(v) + k` with a small constant `k`.
        fn strip_steps(mut e: &IrExpr) -> &IrExpr {
            while let IrExpr::AddSteps { inner, .. } = e {
                e = inner;
            }
            e
        }
        let add_origin = match cur {
            IrExpr::SaturatedBuiltin { builtin, args, .. }
                if matches!(builtin, Builtin::AddInteger) && args.len() == 2 =>
            {
                let (l, r) = (strip_steps(&args[0]), strip_steps(&args[1]));
                match (l, r) {
                    (IrExpr::Var(v), IrExpr::Fixnum(k)) | (IrExpr::Fixnum(k), IrExpr::Var(v)) => {
                        match k.checked_abs() {
                            Some(a) if a <= (1i64 << 32) => {
                                Some((self.resolve_var(*v), *k))
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let old_add_origin = std::mem::replace(
            &mut self.local_add_origin[mapped as usize],
            add_origin,
        );
        let res = if want_raw {
            self.emit_raw_expr(body)
        } else {
            self.emit_expr(body, in_tail)
        };
        self.local_ranges[mapped as usize] = old;
        self.local_delay_func[mapped as usize] = old_delay;
        self.local_add_origin[mapped as usize] = old_add_origin;
        res
    }

    /// Lower a tail Z-combinator self-call `Apply(Apply(e1, e2), next)`
    /// (both sides resolving to bottom `Env(0)`, the 1-node self-passing
    /// wrapper checked once in the entry block) to a native loop backedge:
    /// one predicted-taken branch instead of a `ClosureObj` allocation plus
    /// two indirect calls per iteration. On guard mismatch the exact
    /// original two applies run (cold), so any `Env(0)` value stays sound.
    /// Returns `None` when the shape does not match (normal apply follows).
    fn try_emit_zloop(
        &mut self,
        func: &IrExpr,
        arg: &IrExpr,
    ) -> Option<Option<cranelift_codegen::ir::Value>> {
        let zl = self.zloop?;
        fn strip(mut e: &IrExpr) -> (&IrExpr, i64) {
            let mut steps = 0i64;
            while let IrExpr::AddSteps { steps: s, inner } = e {
                steps += *s as i64;
                e = inner;
            }
            (e, steps)
        }
        let (f1orig, a1orig, outer_func_steps) = match strip(func) {
            (IrExpr::Apply { func: f1, arg: a1 }, steps) => {
                (f1.as_ref(), a1.as_ref(), steps)
            }
            _ => return None,
        };
        let (e1, e2) = match (strip(f1orig).0, strip(a1orig).0) {
            (IrExpr::Var(e1), IrExpr::Var(e2)) => (*e1, *e2),
            _ => return None,
        };
        if self.resolve_var(e1) != VarRef::Env(0) || self.resolve_var(e2) != VarRef::Env(0) {
            return None;
        }
        // `Env(0)` operands are pure immutable loads (no code, no traps,
        // no flow facts), so resolving them up front preserves UPLC
        // evaluation order exactly. Their 1-step variable charges accrue to
        // `pending_steps` and are flushed inside each path below.
        let f1v = self.emit_expr(f1orig, false)?;
        let a1v = self.emit_expr(a1orig, false)?;
        // `f1orig`/`a1orig` charged their own `AddSteps` wrappers inside
        // `emit_expr` above; only the wrappers around the whole inner
        // `Apply` (`outer_func_steps`) are charged here. Flushing before
        // the guard charges every pre-guard step identically on both
        // paths and leaves `pending_steps == 0` for each successor.
        self.add_steps(outer_func_steps);
        self.flush_steps();
        // Branch on the entry-block guard FIRST: `next_arg` is arbitrary
        // guest code and must not run before the guard on the slow path
        // (standard UPLC evaluates `Apply(Apply(e0, e0), next)` by running
        // the inner apply before `next_arg`, so a trapping inner apply
        // must suppress `next_arg` entirely).
        let zloop_blk = self.b.create_block();
        let slow_blk = self.b.create_block();
        self.b.set_cold_block(slow_blk);
        self.b.ins().brif(zl.is_zloop, zloop_blk, &[], slow_blk, &[]);
        // Flow facts learned while emitting `next_arg` on one path must
        // not leak into the other path's emission (SSA values from one
        // block would not dominate the other).
        let flow_snap = self.save_flow();
        // Fast path: `Env(0)` is the pure side-effect-free wrapper, so
        // evaluating `next_arg` here cannot reorder past any trap/trace.
        self.b.switch_to_block(zloop_blk);
        self.b.seal_block(zloop_blk);
        // Inner `Apply(e0, e0)` (2 steps, flushed before entering the
        // wrapper) and wrapper `MakeClosure` (1 step, flushed before
        // `arg` so finite budgets exhaust before a trapping `arg`)
        // happen before `arg` is evaluated in standard UPLC.
        self.add_steps(2);
        self.flush_steps();
        self.add_steps(1);
        self.flush_steps();
        // No early return when `next_arg` diverges: `slow_blk` was
        // already referenced by the guard branch and must still be
        // emitted and sealed below.
        if let Some(next) = self.emit_expr(arg, false) {
            // Outer `Apply(_, next)` (2 steps).
            self.add_steps(2);
            self.flush_steps();
            self.b.ins().jump(zl.header, &[BlockArg::Value(next)]);
        }
        // Slow path (guard mismatch): the exact original two applies in
        // strict left-to-right order (inner apply first, then `next_arg`,
        // then the outer apply). The inner apply runs (and may trap)
        // before `next_arg` is touched. The wrapper really runs here, so
        // it charges its own `MakeClosure` step: only both `Apply`s (2 + 2).
        // `pending_steps` was flushed before the guard, but emitting
        // `arg` on the fast path may have left fresh charges pending;
        // reset so the slow path starts clean.
        self.pending_steps = 0;
        self.restore_flow(&flow_snap);
        self.b.switch_to_block(slow_blk);
        self.b.seal_block(slow_blk);
        // Inner `Apply(Var(e1), Var(e2))` first: flush its variable and
        // apply charges before the call, exactly like the boxed path.
        self.add_steps(2);
        self.flush_steps();
        if let Some(inner) = self.emit_apply_vals(f1v, a1v, false) {
            if let Some(next) = self.emit_expr(arg, false) {
                self.add_steps(2);
                self.flush_steps();
                self.emit_apply_vals(inner, next, true);
            }
        }
        Some(None)
    }

    /// Lower `Let local = MakeDelay(func_id, captures) in body` to a shared
    /// join block when the delay is non-escaping (see
    /// [`delay_is_non_escaping`]). Returns `None` when the heap path must be
    /// kept (escaping uses, cycle/depth/budget guards, unknown target).
    ///
    /// The `Let` + `MakeDelay` step charges are preserved
    /// (`steps + rhs_wrapper_steps + 1`), each tail `Force` charges the
    /// variable (`1`) plus the force (`2`) before jumping, so budgeted and
    /// unbudgeted executions agree bit-for-bit with the heap path.
    fn try_emit_delay_join(
        &mut self,
        local: LocalId,
        func_id: FuncId,
        captures: &[VarRef],
        body: &IrExpr,
        steps: u32,
        rhs_wrapper_steps: i64,
        in_tail: bool,
    ) -> Option<Option<cranelift_codegen::ir::Value>> {
        if !in_tail {
            return None;
        }
        let inline_module = self.inline_module?;
        // A nested delay whose captures name an active join local is a
        // dependent approved by its parent's escape check: the parent
        // already proved its eligibility and reserved its growth up front,
        // so capacity checks (growth and depth) and the escape re-walk are
        // skipped — an approved dependent can never be rejected here and
        // fall back to a heap object reading an unbound join local.
        let is_dependent = captures.iter().any(|c| {
            matches!(
                self.resolve_var(*c),
                VarRef::Local(m) if self.join_delays.iter().any(|j| j.bottom_local == m)
            )
        });
        if !is_dependent {
            let used_depth = self.inline_stack.len() + self.active_joins.len();
            if used_depth >= MAX_INLINE_DEPTH {
                return None;
            }
        }
        // Loop-aware join budget: actual loop functions flatten generously
        // (per-iteration allocation elimination), while non-loop functions
        // keep cold delay bodies lazily compiled. `is_loop_fn` is invariant
        // for the whole function, so a dependent approved by its parent
        // under this cap is judged under the same cap inside the join block
        // (where `loop_single`/`loop_raw` are temporarily taken).
        let (max_body, max_growth) = if self.is_loop_fn {
            (
                crate::ir_inline::MAX_JOIN_BODY_NODES,
                crate::ir_inline::MAX_INLINE_GROWTH,
            )
        } else {
            (
                crate::ir_inline::MAX_NONLOOP_JOIN_BODY_NODES,
                crate::ir_inline::MAX_NONLOOP_INLINE_GROWTH,
            )
        };
        // Scope the module borrow: the body is cloned so emission below can
        // freely reborrow `self`.
        let (target_num_locals, target_body) = {
            let target = direct_target(inline_module, func_id)?;
            if !matches!(target.kind, FuncKind::Delay) {
                return None;
            }
            if target.env_len as usize != captures.len() {
                return None;
            }
            // Cycle guard: a delay body forcing itself stays outlined.
            if self.active_joins.contains(&func_id) {
                return None;
            }
            // The target body must be small and clean: no `LoopContinue`
            // (it names the lexically enclosing loop header, which the join
            // block is not under). `Force` of outer join points is fine.
            // Per-delay cap plus cumulative per-function growth budget, so
            // one pathological module cannot bloat any single function.
            let ScanOutcome::Inline { nodes } =
                crate::ir_inline::scan_body(&target.body, max_body)
            else {
                return None;
            };
            if !is_dependent {
                // Reserve the whole dependent join group up front: every
                // nested dependent deducts its body from `remaining`, so the
                // group is eliminated only when it fully fits. Dependents
                // approved here skip growth accounting when they lower
                // (their nodes are already reserved), which makes it
                // impossible for them to fail the growth cap later.
                if self.inlined_nodes + nodes > max_growth {
                    return None;
                }
                let initial =
                    max_growth.saturating_sub(self.inlined_nodes + nodes);
                let mut remaining = initial;
                // Every use must be a tail `Force` or a capture of a nested
                // join-eligible `MakeDelay` within the remaining depth
                // budget.
                let used_depth = self.inline_stack.len() + self.active_joins.len();
                let rem_depth = MAX_INLINE_DEPTH - used_depth;
                let mut next_active = self.active_joins.clone();
                next_active.push(func_id);
                if !crate::ir_inline::delay_is_non_escaping_in_module(
                    local,
                    body,
                    in_tail,
                    inline_module,
                    &next_active,
                    rem_depth - 1,
                    &mut remaining,
                    max_body,
                ) {
                    return None;
                }
                self.inlined_nodes += nodes + (initial - remaining);
            }
            (target.num_locals, target.body.clone())
        };
        // Pre-resolve captures through any active outer frame so the new
        // frame's `env_map` always names bottom-scope (real caller) slots,
        // with the matching caller-proven ranges.
        let (outer_local_map, outer_env_map) = match self.inline_stack.last() {
            Some(f) => (Some(f.local_map.as_slice()), Some(f.env_map.as_slice())),
            None => (None, None),
        };
        let env_map: Vec<VarRef> = captures
            .iter()
            .map(|c| resolve_capture(*c, outer_local_map, outer_env_map))
            .collect();
        let env_ranges: Vec<Option<IntRange>> =
            captures.iter().map(|c| self.range_of_varref(*c)).collect();
        let mapped = self.map_local(local);
        // Preserve the exact step accounting of the heap path: `Let` steps
        // plus the single `MakeDelay` step plus every `AddSteps` wrapper
        // stripped around `rhs` (the heap path charges them while
        // evaluating `rhs`; the join path never evaluates it).
        self.add_steps(steps as i64 + rhs_wrapper_steps + 1);
        self.join_delays.push(JoinDelay {
            bottom_local: mapped,
            env_map,
            env_ranges,
            join_blk: None,
            used: false,
        });
        // The binding holds a heap object on the slow path (unproven here);
        // record the delay target for `Force` return-range facts.
        let old_range = std::mem::replace(&mut self.local_ranges[mapped as usize], None);
        let old_delay = std::mem::replace(
            &mut self.local_delay_func[mapped as usize],
            Some(func_id),
        );
        // Every `Force(local)` is lexically inside `body`, which the `Let`
        // site strictly dominates, so the flow facts live right before
        // `body` dominate the shared join block too (SSA values and proven
        // ranges alike). Snapshot them for the join body below; the slot
        // for `local` itself is cleared defensively (it is freshly bound
        // here, so no fact about it can predate the `Let`).
        let mut pre_body_flow = self.save_flow();
        if (mapped as usize) < pre_body_flow.local_raw.len() {
            pre_body_flow.local_raw[mapped as usize] = None;
            pre_body_flow.local_rng[mapped as usize] = None;
        }
        let res = self.emit_expr(body, in_tail);
        self.local_ranges[mapped as usize] = old_range;
        self.local_delay_func[mapped as usize] = old_delay;
        let entry = self.join_delays.pop().expect("join stack balanced");
        if entry.used {
            if let Some(v) = res {
                // Terminate the open fallthrough block from `body` before
                // switching to the shared join block.
                self.flush_steps();
                self.b.ins().return_(&[v]);
            }
            let join_blk = entry.join_blk.expect("used join has a block");
            self.b.switch_to_block(join_blk);
            self.b.seal_block(join_blk);
            // Fresh bottom-scope locals for the target's locals; the frame
            // carries the caller-proven `Env` facts into the join body.
            let base = self.locals.len();
            for _ in 0..target_num_locals {
                self.locals.push(self.b.declare_var(types::I64));
                self.local_ranges.push(None);
                self.local_delay_func.push(None);
                self.local_add_origin.push(None);
            }
            let local_map: Vec<LocalId> =
                (0..target_num_locals).map(|j| (base + j as usize) as LocalId).collect();
            self.inline_stack.push(InlineFrame {
                local_map,
                env_map: entry.env_map,
                env_ranges: entry.env_ranges,
            });
            self.active_joins.push(func_id);
            // The target body leaves its own loop context behind: its
            // `CallLoop`s emit as ordinary calls (a delay body never names
            // the caller's loop headers; `LoopContinue` was rejected above).
            let saved_single = self.loop_single.take();
            let saved_raw = self.loop_raw.take();
            let saved_boxed = self.loop_boxed.take();
            let saved_in_raw = std::mem::replace(&mut self.in_raw_loop, false);
            // The join block has one predecessor per `Force` site: facts
            // learned on only one incoming path do not hold inside, so
            // branch-local facts are discarded — but facts proven before
            // the `Let` (`pre_body_flow`) strictly dominate every `Force`
            // site and therefore the join block, so they are preserved.
            let flow_snap = self.save_flow();
            self.restore_flow(&pre_body_flow);
            let body_val = self.emit_expr(&target_body, true);
            self.restore_flow(&flow_snap);
            self.in_raw_loop = saved_in_raw;
            self.loop_single = saved_single;
            self.loop_raw = saved_raw;
            self.loop_boxed = saved_boxed;
            self.active_joins.pop();
            self.inline_stack.pop();
            if let Some(v) = body_val {
                self.flush_steps();
                self.b.ins().return_(&[v]);
            }
            return Some(None);
        }
        Some(res)
    }

    /// Emit an expression known (by the caller's proof) to evaluate to a
    /// fixnum, leaving its UNBOXED payload. Mirrors the WASM backend's raw
    /// emission: unsupported producers run the full boxed implementation
    /// (preserving every trap) and are unboxed afterwards.
    fn emit_raw_expr(&mut self, e: &IrExpr) -> Option<cranelift_codegen::ir::Value> {
        match e {
            IrExpr::Var(VarRef::Local(i)) => {
                let mapped = self.map_local(*i);
                if self.local_ranges[mapped as usize].is_none() {
                    // Flow-sensitive fallback: a dominating `MemLoad*` /
                    // `MemStore*` already proved this variable a fixnum and
                    // stashed its raw payload. Otherwise full boxed
                    // evaluation, then unbox (the caller's proof guarantees
                    // the result is a fixnum).
                    if let Some(raw) =
                        self.flow_raw.get(mapped as usize).copied().flatten()
                    {
                        self.add_steps(1);
                        return Some(raw);
                    }
                    let v = self.emit_expr(e, false)?;
                    return Some(self.b.ins().sshr_imm(v, 1));
                }
                self.add_steps(1);
                Some(self.b.use_var(self.locals[mapped as usize]))
            }
            IrExpr::Var(v @ VarRef::Env(_)) => {
                // `Env` slots are immutable: reuse a dominating raw payload
                // when one was stashed, else boxed evaluation + unbox.
                if let Some(raw) = match self.resolve_var(*v) {
                    VarRef::Local(id) => {
                        self.flow_raw.get(id as usize).copied().flatten()
                    }
                    VarRef::Env(s) => {
                        self.flow_env_raw.get(s as usize).copied().flatten()
                    }
                } {
                    self.add_steps(1);
                    return Some(raw);
                }
                let v = self.emit_expr(e, false)?;
                Some(self.b.ins().sshr_imm(v, 1))
            }
            IrExpr::Fixnum(n) => {
                self.add_steps(1);
                Some(self.b.ins().iconst(types::I64, n.wrapping_shl(1) >> 1))
            }
            IrExpr::Const(id) => {
                if let Some(raw) = self.const_raw(*id) {
                    self.add_steps(1);
                    Some(self.b.ins().iconst(types::I64, raw))
                } else {
                    let v = self.emit_const_tagged(*id);
                    // Caller holds a fixnum proof; step accounting is the
                    // single tagged-const step inside `emit_const_tagged`.
                    Some(self.b.ins().sshr_imm(v, 1))
                }
            }
            IrExpr::Let {
                local,
                rhs,
                body,
                steps,
            } => self.emit_let(*local, rhs, body, *steps, false, true),
            IrExpr::AddSteps { steps, inner } => {
                self.add_steps(*steps as i64);
                self.emit_raw_expr(inner)
            }
            IrExpr::IfThenElse {
                cond,
                then_branch,
                else_branch,
                steps,
            } => {
                // wasm2uplc's unsigned conversion: zero branches, zero tags.
                // Disabled under budget tracking so path-dependent literal,
                // branch, and addition step/budget charges stay exact.
                if !self.track_budget {
                    if let Some(x) = iranges::unsigned_source(cond, then_branch, else_branch) {
                        if self.range_of(x).is_some_and(|r| IntRange::I32.contains(r)) {
                            let raw = self.emit_raw_expr(x)?;
                            let w32 = self.b.ins().ireduce(types::I32, raw);
                            return Some(self.b.ins().uextend(types::I64, w32));
                        }
                    }
                }
                // Fused predicate when the condition is a proven integer
                // comparison; otherwise full `Bool` discrimination (with the
                // type-error arm), exactly like the tagged path.
                enum RawCond {
                    Fused(cranelift_codegen::ir::Value, i64, i64),
                    Bool(cranelift_codegen::ir::Value),
                }
                let cond_v = match self.raw_condition(cond, true) {
                    CondEmit::Pred(pred) => RawCond::Fused(pred, 0, 0),
                    CondEmit::FusedIf01 {
                        pred,
                        then_steps,
                        else_steps,
                    } => RawCond::Fused(pred, then_steps, else_steps),
                    CondEmit::Diverged => return None,
                    CondEmit::NotProven => RawCond::Bool(self.emit_expr(cond, false)?),
                };
                let (b_cpu, b_mem) = cost::builtin_cost(Builtin::IfThenElse);
                let total_steps = self.take_steps() + (*steps as i64);
                if self.track_budget {
                    self.emit_charge_budget(
                        total_steps * cost::STEP_CPU + b_cpu,
                        total_steps * cost::STEP_MEM + b_mem,
                    );
                }
                let then_blk = self.b.create_block();
                let else_blk = self.b.create_block();
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                let (then_side_steps, else_side_steps) = match cond_v {
                    RawCond::Fused(pred, then_steps, else_steps) => {
                        self.b.ins().brif(pred, then_blk, &[], else_blk, &[]);
                        (then_steps, else_steps)
                    }
                    RawCond::Bool(c_val) => {
                        let check_false_blk = self.b.create_block();
                        let err_blk = self.b.create_block();
                        let is_true =
                            self.b.ins().icmp_imm(IntCC::Equal, c_val, VAL_TRUE as i64);
                        self.b
                            .ins()
                            .brif(is_true, then_blk, &[], check_false_blk, &[]);
                        self.b.switch_to_block(check_false_blk);
                        self.b.seal_block(check_false_blk);
                        let is_false =
                            self.b.ins().icmp_imm(IntCC::Equal, c_val, VAL_FALSE as i64);
                        self.b.ins().brif(is_false, else_blk, &[], err_blk, &[]);
                        self.b.switch_to_block(err_blk);
                        self.b.seal_block(err_blk);
                        self.emit_type_error(1);
                        (0, 0)
                    }
                };
                // Fused `IfThenElse(1, 0)` core steps: the skipped inner
                // branch charges only on its taken side (see
                // `CondEmit::FusedIf01`). Flow facts are path-local across
                // the fork.
                let flow_snap = self.save_flow();
                self.b.switch_to_block(then_blk);
                self.b.seal_block(then_blk);
                self.add_steps(then_side_steps);
                let mut merged = false;
                if let Some(v) = self.emit_raw_expr(then_branch) {
                    self.flush_steps();
                    self.b.ins().jump(merge_blk, &[BlockArg::Value(v)]);
                    merged = true;
                }
                self.restore_flow(&flow_snap);
                self.b.switch_to_block(else_blk);
                self.b.seal_block(else_blk);
                self.add_steps(else_side_steps);
                if let Some(v) = self.emit_raw_expr(else_branch) {
                    self.flush_steps();
                    self.b.ins().jump(merge_blk, &[BlockArg::Value(v)]);
                    merged = true;
                }
                self.restore_flow(&flow_snap);
                self.b.seal_block(merge_blk);
                if merged {
                    self.b.switch_to_block(merge_blk);
                    Some(self.b.block_params(merge_blk)[0])
                } else {
                    None
                }
            }
            IrExpr::SaturatedBuiltin {
                builtin,
                args,
                steps,
            } => match self.emit_proven_saturated(*builtin, args, *steps) {
                ProvenEmit::RawInt(raw) => Some(raw),
                ProvenEmit::Tagged(v) => Some(self.b.ins().sshr_imm(v, 1)),
                ProvenEmit::Diverged => None,
                ProvenEmit::NotProven => {
                    let v = self.emit_expr(e, false)?;
                    Some(self.b.ins().sshr_imm(v, 1))
                }
            },
            _ => {
                // Shared fallback (also used for backedge args covered by a
                // loop invariant): full boxed evaluation, then unbox. The
                // caller's proof guarantees the result is a fixnum.
                let v = self.emit_expr(e, false)?;
                Some(self.b.ins().sshr_imm(v, 1))
            }
        }
    }

    /// Whether `raw_condition(cond, false)` would commit (return `Pred`
    /// or `Diverged` rather than `NotProven`): the `cond` head, after
    /// `AddSteps` wrappers, is a two-operand integer comparison whose
    /// operands both have proven ranges. Pure check — emits no IR and
    /// mutates no `pending_steps` — so callers can charge pre-condition
    /// steps before committing to the raw emission.
    fn can_raw_cmp(&mut self, cond: &IrExpr) -> bool {
        let mut cur = cond;
        while let IrExpr::AddSteps { inner, .. } = cur {
            cur = inner;
        }
        match cur {
            IrExpr::SaturatedBuiltin { builtin, args, .. }
                if matches!(
                    builtin,
                    Builtin::EqualsInteger
                        | Builtin::LessThanInteger
                        | Builtin::LessThanEqualsInteger
                ) && args.len() == 2 =>
            {
                self.range_of(&args[0]).is_some() && self.range_of(&args[1]).is_some()
            }
            _ => false,
        }
    }

    /// Fuse `EqualsInteger(IfThenElse(c, 1, 0), k)` (and the mirrored
    /// operand/branch orders) directly into `c`'s predicate, skipping both
    /// `Bool` materializations. Returns `None` when the shape does not
    /// match; otherwise the fused predicate (or `Diverged`/`NotProven` when
    /// the inner condition does not fuse). Step accounting matches the boxed
    /// path exactly: wrapper steps plus the inner `if` and `==` charges.
    fn fused_if01_eq(
        &mut self,
        args: &[IrExpr],
        eq_steps: u32,
        wrapper_steps: i64,
    ) -> Option<CondEmit> {
        fn strip(mut e: &IrExpr) -> (&IrExpr, i64) {
            let mut s = 0i64;
            while let IrExpr::AddSteps { steps, inner } = e {
                s += *steps as i64;
                e = inner;
            }
            (e, s)
        }
        for (a, b) in [(0usize, 1usize), (1, 0)] {
            let (ia, a_steps) = strip(&args[a]);
            let IrExpr::IfThenElse {
                cond: c,
                then_branch,
                else_branch,
                steps: iff_steps,
            } = ia
            else {
                continue;
            };
            let (ib, b_steps) = strip(&args[b]);
            let IrExpr::Fixnum(k) = ib else { continue };
            if !(*k == 0 || *k == 1) {
                continue;
            }
            let (t, t_steps) = strip(then_branch);
            let (e, e_steps) = strip(else_branch);
            let (tv, ev) = match (t, e) {
                (IrExpr::Fixnum(tv), IrExpr::Fixnum(ev)) => (*tv, *ev),
                _ => continue,
            };
            if !((tv == 1 && ev == 0) || (tv == 0 && ev == 1)) {
                continue;
            }
            // Probe first with the pure eligibility check: when it fails,
            // no steps have been added and the boxed fallback charges the
            // wrappers exactly once. When it succeeds, fusion is committed
            // (`raw_condition(c, false)` below can only return `Pred` or
            // `Diverged`; `allow_if01 = false` keeps a nested fused result
            // from being discarded and `c` evaluated twice), so the
            // pre-`c` charges land BEFORE `c` evaluates, in exact UPLC
            // left-to-right order, and survive a diverging `c`.
            if !self.can_raw_cmp(c) {
                continue;
            }
            self.add_steps(wrapper_steps);
            if a == 1 {
                // `Fixnum(k)` is the LEFT operand: evaluated before the
                // `IfThenElse` (charge its wrappers plus the core now).
                self.add_steps(b_steps + 1);
            }
            self.add_steps(a_steps);
            if self.track_budget {
                self.flush_steps();
            }
            let inner = match self.raw_condition(c, false) {
                CondEmit::Pred(p) => p,
                CondEmit::Diverged => return Some(CondEmit::Diverged),
                _ => unreachable!("can_raw_cmp guaranteed Pred or Diverged"),
            };
            if a == 0 {
                // `Fixnum(k)` is the RIGHT operand: evaluated only after
                // the `IfThenElse` completes.
                self.add_steps(b_steps + 1);
            }
            // The skipped inner branch costs its wrappers plus the
            // `Fixnum` core on exactly one taken path (charged per-side by
            // the caller). When `pred` is inverted, the taken
            // (`pred`-true) branch is the inner `else` branch, and vice
            // versa.
            let (if_cpu, if_mem) = cost::builtin_cost(Builtin::IfThenElse);
            let (eq_cpu, eq_mem) = cost::builtin_cost(Builtin::EqualsInteger);
            let total = self.take_steps() + (*iff_steps as i64) + (eq_steps as i64);
            if self.track_budget {
                self.emit_charge_budget(
                    total * cost::STEP_CPU + if_cpu + eq_cpu,
                    total * cost::STEP_MEM + if_mem + eq_mem,
                );
            }
            let inverted = (tv == 1) != (*k == 1);
            let pred = if inverted {
                self.b.ins().bxor_imm(inner, 1)
            } else {
                inner
            };
            let (then_steps, else_steps) = if inverted {
                (e_steps + 1, t_steps + 1)
            } else {
                (t_steps + 1, e_steps + 1)
            };
            return Some(CondEmit::FusedIf01 {
                pred,
                then_steps,
                else_steps,
            });
        }
        None
    }

    /// Fuse an integer comparison into a branch predicate, skipping the
    /// `Bool` materialization and the tag diamond. Probing is side-effect free
    /// on `CondEmit::NotProven`; operand divergence returns `CondEmit::Diverged`
    /// so callers never retry into a terminated block.
    fn raw_condition(&mut self, cond: &IrExpr, allow_if01: bool) -> CondEmit {
        let mut cur = cond;
        let mut wrapper_steps: i64 = 0;
        while let IrExpr::AddSteps { steps, inner } = cur {
            wrapper_steps += *steps as i64;
            cur = inner;
        }
        match cur {
            IrExpr::SaturatedBuiltin { builtin, args, steps }
                if matches!(
                    builtin,
                    Builtin::EqualsInteger
                        | Builtin::LessThanInteger
                        | Builtin::LessThanEqualsInteger
                ) && args.len() == 2 =>
            {
                if allow_if01 && *builtin == Builtin::EqualsInteger {
                    if let Some(fused) = self.fused_if01_eq(args, *steps, wrapper_steps) {
                        return fused;
                    }
                }
                let (ar, br) = (self.range_of(&args[0]), self.range_of(&args[1]));
                if ar.is_none() || br.is_none() {
                    return CondEmit::NotProven;
                }
                self.add_steps(wrapper_steps);
                let Some(a) = self.emit_raw_expr(&args[0]) else {
                    return CondEmit::Diverged;
                };
                let Some(b) = self.emit_raw_expr(&args[1]) else {
                    return CondEmit::Diverged;
                };
                let (b_cpu, b_mem) = cost::builtin_cost(*builtin);
                let total_steps = self.take_steps() + (*steps as i64);
                if self.track_budget {
                    self.emit_charge_budget(
                        total_steps * cost::STEP_CPU + b_cpu,
                        total_steps * cost::STEP_MEM + b_mem,
                    );
                }
                let cc = match builtin {
                    Builtin::EqualsInteger => IntCC::Equal,
                    Builtin::LessThanInteger => IntCC::SignedLessThan,
                    _ => IntCC::SignedLessThanOrEqual,
                };
                CondEmit::Pred(self.b.ins().icmp(cc, a, b))
            }
            _ => CondEmit::NotProven,
        }
    }

    /// Branchless raw evaluation for fully proven builtins. Distinguishes
    /// raw fixnums, already-tagged non-fixnum results (`Bool`/`Unit`),
    /// divergence (a sub-expression trapped), and non-proven fallbacks.
    fn emit_proven_saturated(
        &mut self,
        b_kind: Builtin,
        args: &[IrExpr],
        steps: u32,
    ) -> ProvenEmit {
        match b_kind {
            Builtin::AddInteger | Builtin::SubtractInteger | Builtin::MultiplyInteger => {
                if args.len() != 2 {
                    return ProvenEmit::NotProven;
                }
                let rs = [self.range_of(&args[0]), self.range_of(&args[1])];
                if rs.iter().any(Option::is_none)
                    || iranges::builtin_range(b_kind, &rs).is_none()
                {
                    return ProvenEmit::NotProven;
                }
                let Some(a) = self.emit_raw_expr(&args[0]) else {
                    return ProvenEmit::Diverged;
                };
                let Some(b) = self.emit_raw_expr(&args[1]) else {
                    return ProvenEmit::Diverged;
                };
                self.charge_saturated(b_kind, steps);
                ProvenEmit::RawInt(match b_kind {
                    Builtin::AddInteger => self.b.ins().iadd(a, b),
                    Builtin::SubtractInteger => self.b.ins().isub(a, b),
                    _ => self.b.ins().imul(a, b),
                })
            }
            Builtin::EqualsInteger
            | Builtin::LessThanInteger
            | Builtin::LessThanEqualsInteger => {
                if args.len() != 2 {
                    return ProvenEmit::NotProven;
                }
                let (ar, br) = (self.range_of(&args[0]), self.range_of(&args[1]));
                if ar.is_none() || br.is_none() {
                    return ProvenEmit::NotProven;
                }
                let Some(a) = self.emit_raw_expr(&args[0]) else {
                    return ProvenEmit::Diverged;
                };
                let Some(b) = self.emit_raw_expr(&args[1]) else {
                    return ProvenEmit::Diverged;
                };
                self.charge_saturated(b_kind, steps);
                let cc = match b_kind {
                    Builtin::EqualsInteger => IntCC::Equal,
                    Builtin::LessThanInteger => IntCC::SignedLessThan,
                    _ => IntCC::SignedLessThanOrEqual,
                };
                let cmp = self.b.ins().icmp(cc, a, b);
                let t_val = self.b.ins().iconst(types::I64, VAL_TRUE as i64);
                let f_val = self.b.ins().iconst(types::I64, VAL_FALSE as i64);
                ProvenEmit::Tagged(self.b.ins().select(cmp, t_val, f_val))
            }
            Builtin::I32Add
            | Builtin::I32Sub
            | Builtin::I32Mul
            | Builtin::I32And
            | Builtin::I32Or
            | Builtin::I32Xor
            | Builtin::I32Shl
            | Builtin::I32ShrU
            | Builtin::I32Sar => {
                if args.len() != 2 {
                    return ProvenEmit::NotProven;
                }
                let rs = [self.range_of(&args[0]), self.range_of(&args[1])];
                if rs.iter().any(Option::is_none)
                    || iranges::builtin_range(b_kind, &rs).is_none()
                {
                    return ProvenEmit::NotProven;
                }
                // Zero-cost identity: `x + 0`, `x - 0`, `x | 0`, `x ^ 0`
                // with `x: I32` is just `x` — the i32 reduction the operation
                // would perform is already the identity on `x`, so zero
                // arithmetic is emitted (steps still charged).
                if matches!(
                    b_kind,
                    Builtin::I32Add | Builtin::I32Sub | Builtin::I32Or | Builtin::I32Xor
                ) {
                    for (x, z) in [(0usize, 1usize), (1, 0)] {
                        if rs[z]
                            != (Some(IntRange {
                                lo: 0,
                                hi: 0,
                            }))
                            || !rs[x].is_some_and(|r| IntRange::I32.contains(r))
                        {
                            continue;
                        }
                        // `0 - x` is not the identity.
                        if b_kind == Builtin::I32Sub && x != 0 {
                            continue;
                        }
                        // Evaluate both operands in order (preserving every
                        // step charge and trap) and keep only the value: the
                        // dead zero is dropped by Cranelift's DCE.
                        let Some(first) = self.emit_raw_expr(&args[0]) else {
                            return ProvenEmit::Diverged;
                        };
                        let Some(second) = self.emit_raw_expr(&args[1]) else {
                            return ProvenEmit::Diverged;
                        };
                        let v = if x == 0 { first } else { second };
                        self.charge_saturated(b_kind, steps);
                        return ProvenEmit::RawInt(v);
                    }
                }
                let Some(a) = self.emit_raw_expr(&args[0]) else {
                    return ProvenEmit::Diverged;
                };
                let Some(b) = self.emit_raw_expr(&args[1]) else {
                    return ProvenEmit::Diverged;
                };
                self.charge_saturated(b_kind, steps);
                let a32 = self.b.ins().ireduce(types::I32, a);
                let b32 = self.b.ins().ireduce(types::I32, b);
                let r32 = match b_kind {
                    Builtin::I32Add => self.b.ins().iadd(a32, b32),
                    Builtin::I32Sub => self.b.ins().isub(a32, b32),
                    Builtin::I32Mul => self.b.ins().imul(a32, b32),
                    Builtin::I32And => self.b.ins().band(a32, b32),
                    Builtin::I32Or => self.b.ins().bor(a32, b32),
                    Builtin::I32Xor => self.b.ins().bxor(a32, b32),
                    Builtin::I32Shl => {
                        let sh = self.b.ins().band_imm(b32, 31);
                        self.b.ins().ishl(a32, sh)
                    }
                    Builtin::I32ShrU => {
                        let sh = self.b.ins().band_imm(b32, 31);
                        self.b.ins().ushr(a32, sh)
                    }
                    _ => {
                        let sh = self.b.ins().band_imm(b32, 31);
                        self.b.ins().sshr(a32, sh)
                    }
                };
                // Raw i32 result sign-extended; caller re-tags if needed.
                ProvenEmit::RawInt(self.b.ins().sextend(types::I64, r32))
            }
            Builtin::FixedMul16 => {
                if args.len() != 2 {
                    return ProvenEmit::NotProven;
                }
                let rs = [self.range_of(&args[0]), self.range_of(&args[1])];
                if rs.iter().any(Option::is_none)
                    || iranges::builtin_range(b_kind, &rs).is_none()
                {
                    return ProvenEmit::NotProven;
                }
                let Some(a) = self.emit_raw_expr(&args[0]) else {
                    return ProvenEmit::Diverged;
                };
                let Some(b) = self.emit_raw_expr(&args[1]) else {
                    return ProvenEmit::Diverged;
                };
                self.charge_saturated(b_kind, steps);
                let a32 = self.b.ins().ireduce(types::I32, a);
                let b32 = self.b.ins().ireduce(types::I32, b);
                let a64 = self.b.ins().sextend(types::I64, a32);
                let b64 = self.b.ins().sextend(types::I64, b32);
                let prod = self.b.ins().imul(a64, b64);
                let shifted = self.b.ins().sshr_imm(prod, 16);
                let r32 = self.b.ins().ireduce(types::I32, shifted);
                ProvenEmit::RawInt(self.b.ins().sextend(types::I64, r32))
            }
            _ => {
                let addr_range = args.first().and_then(|a| self.range_of(a));
                self.emit_proven_guarded(b_kind, args, steps, addr_range)
            }
        }
    }

    /// Proven but guard-needing builtins: `I32Div*`, `FixedDiv16`, `MemLoad*`
    /// (<= 32-bit, always fixnum), `MemStore*`. All operands/addresses are
    /// proven fixnums, so the tag diamond is skipped; only semantic guards
    /// (division by zero, saturation, guest bounds) remain, each diverting to
    /// a cold slow block that runs the exact boxed implementation.
    fn emit_proven_guarded(
        &mut self,
        b_kind: Builtin,
        args: &[IrExpr],
        steps: u32,
        addr_range: Option<IntRange>,
    ) -> ProvenEmit {
        match b_kind {
            Builtin::I32DivS | Builtin::I32DivU | Builtin::I32RemS | Builtin::I32RemU => {
                if args.len() != 2 {
                    return ProvenEmit::NotProven;
                }
                let rs = [self.range_of(&args[0]), self.range_of(&args[1])];
                if rs.iter().any(Option::is_none)
                    || iranges::builtin_range(b_kind, &rs).is_none()
                {
                    return ProvenEmit::NotProven;
                }
                let (ar, br) = (rs[0].unwrap(), rs[1].unwrap());
                let Some(a) = self.emit_raw_expr(&args[0]) else {
                    return ProvenEmit::Diverged;
                };
                let Some(b) = self.emit_raw_expr(&args[1]) else {
                    return ProvenEmit::Diverged;
                };
                self.charge_saturated(b_kind, steps);
                let a32 = self.b.ins().ireduce(types::I32, a);
                let b32 = self.b.ins().ireduce(types::I32, b);
                // Fully branchless only when `b32` (after i32 reduction!)
                // is guaranteed non-zero and signed MIN/-1 is excluded.
                let b_fits_word = IntRange::I32.contains(br) || IntRange::U32.contains(br);
                let no_zero = b_fits_word && (br.lo > 0 || br.hi < 0);
                let signed = matches!(b_kind, Builtin::I32DivS | Builtin::I32RemS);
                let min_edge = signed
                    && (!IntRange::I32.contains(ar)
                        || (ar.lo <= i32::MIN as i64 && ar.hi >= i32::MIN as i64))
                    && (!IntRange::I32.contains(br) || (br.lo <= -1 && br.hi >= -1));
                if no_zero && !min_edge {
                    let r32 = match b_kind {
                        Builtin::I32DivS => self.b.ins().sdiv(a32, b32),
                        Builtin::I32DivU => self.b.ins().udiv(a32, b32),
                        Builtin::I32RemS => self.b.ins().srem(a32, b32),
                        _ => self.b.ins().urem(a32, b32),
                    };
                    let e = self.b.ins().sextend(types::I64, r32);
                    return ProvenEmit::RawInt(e);
                }
                let b_nz = self.b.ins().icmp_imm(IntCC::NotEqual, b32, 0);
                let fast_ok = if min_edge {
                    let is_min = self.b.ins().icmp_imm(IntCC::Equal, a32, i32::MIN as i64);
                    let is_m1 = self.b.ins().icmp_imm(IntCC::Equal, b32, -1);
                    let bad = self.b.ins().band(is_min, is_m1);
                    let not_bad = self.b.ins().bxor_imm(bad, 1);
                    self.b.ins().band(b_nz, not_bad)
                } else {
                    b_nz
                };
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let r32 = match b_kind {
                    Builtin::I32DivS => self.b.ins().sdiv(a32, b32),
                    Builtin::I32DivU => self.b.ins().udiv(a32, b32),
                    Builtin::I32RemS => self.b.ins().srem(a32, b32),
                    _ => self.b.ins().urem(a32, b32),
                };
                let enc = self.b.ins().sextend(types::I64, r32);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(enc)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                self.flush_steps();
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                // Slow path needs tagged operands: re-tag the raw values.
                let at = self.b.ins().ishl_imm(a, 1);
                let bt = self.b.ins().ishl_imm(b, 1);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, at, bt]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                let slow_raw = self.b.ins().sshr_imm(slow_res, 1);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_raw)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                ProvenEmit::RawInt(self.b.block_params(merge_blk)[0])
            }
            Builtin::FixedDiv16 => {
                if args.len() != 2 {
                    return ProvenEmit::NotProven;
                }
                let rs = [self.range_of(&args[0]), self.range_of(&args[1])];
                if rs.iter().any(Option::is_none)
                    || iranges::builtin_range(b_kind, &rs).is_none()
                {
                    return ProvenEmit::NotProven;
                }
                let Some(a) = self.emit_raw_expr(&args[0]) else {
                    return ProvenEmit::Diverged;
                };
                let Some(b) = self.emit_raw_expr(&args[1]) else {
                    return ProvenEmit::Diverged;
                };
                self.charge_saturated(b_kind, steps);
                // Bit-for-bit the tagged fast path's computation, minus the
                // tag diamond. Proven fixnum operands never take the slow
                // path there either, so neither do they here.
                let a32 = self.b.ins().ireduce(types::I32, a);
                let b32 = self.b.ins().ireduce(types::I32, b);
                let a64 = self.b.ins().sextend(types::I64, a32);
                let b64 = self.b.ins().sextend(types::I64, b32);
                let sat_blk = self.b.create_block();
                let norm_blk = self.b.create_block();
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                let a_neg = self.b.ins().icmp_imm(IntCC::SignedLessThan, a64, 0);
                let a_abs = {
                    let n = self.b.ins().ineg(a64);
                    self.b.ins().select(a_neg, n, a64)
                };
                let b_neg = self.b.ins().icmp_imm(IntCC::SignedLessThan, b64, 0);
                let b_abs = {
                    let n = self.b.ins().ineg(b64);
                    self.b.ins().select(b_neg, n, b64)
                };
                let lhs = self.b.ins().ushr_imm(a_abs, 14);
                let cond_sat =
                    self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, lhs, b_abs);
                self.b.ins().brif(cond_sat, sat_blk, &[], norm_blk, &[]);
                self.b.switch_to_block(sat_blk);
                self.b.seal_block(sat_blk);
                let xor64 = {
                    let x = self.b.ins().bxor(a32, b32);
                    self.b.ins().sextend(types::I64, x)
                };
                let sign_neg = self.b.ins().icmp_imm(IntCC::SignedLessThan, xor64, 0);
                let sat_min = self.b.ins().iconst(types::I64, i32::MIN as i64);
                let sat_max = self.b.ins().iconst(types::I64, i32::MAX as i64);
                let sat_val = self.b.ins().select(sign_neg, sat_min, sat_max);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(sat_val)]);
                self.b.switch_to_block(norm_blk);
                self.b.seal_block(norm_blk);
                let shifted = self.b.ins().ishl_imm(a64, 16);
                let q = self.b.ins().sdiv(shifted, b64);
                let r32 = self.b.ins().ireduce(types::I32, q);
                let norm_enc = self.b.ins().sextend(types::I64, r32);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(norm_enc)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                ProvenEmit::RawInt(self.b.block_params(merge_blk)[0])
            }
            Builtin::MemLoadI8
            | Builtin::MemLoadU8
            | Builtin::MemLoadI16
            | Builtin::MemLoadU16
            | Builtin::MemLoadI32
            | Builtin::MemLoadU32 => {
                if args.len() != 1 || addr_range.is_none() {
                    return ProvenEmit::NotProven;
                }
                let width: i64 = match b_kind {
                    Builtin::MemLoadI8 | Builtin::MemLoadU8 => 1,
                    Builtin::MemLoadI16 | Builtin::MemLoadU16 => 2,
                    _ => 4,
                };
                let Some(raw) = self.emit_raw_expr(&args[0]) else {
                    return ProvenEmit::Diverged;
                };
                self.charge_saturated(b_kind, steps);
                // Single unsigned compare against the hoisted saturating
                // limit: exact for every mem_len (incl. 0 and mem_len < width)
                // and every raw (negative wraps huge and fails).
                let limit = self.mem_limit_for(width);
                let fast_ok = self
                    .b
                    .ins()
                    .icmp(IntCC::UnsignedLessThan, raw, limit);
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let addr = self.b.ins().iadd(self.mem_base, raw);
                let flags = MemFlags::new();
                let raw_val = match b_kind {
                    Builtin::MemLoadI8 => {
                        let v = self.b.ins().load(types::I8, flags, addr, 0);
                        self.b.ins().sextend(types::I64, v)
                    }
                    Builtin::MemLoadU8 => {
                        let v = self.b.ins().load(types::I8, flags, addr, 0);
                        self.b.ins().uextend(types::I64, v)
                    }
                    Builtin::MemLoadI16 => {
                        let v = self.b.ins().load(types::I16, flags, addr, 0);
                        self.b.ins().sextend(types::I64, v)
                    }
                    Builtin::MemLoadU16 => {
                        let v = self.b.ins().load(types::I16, flags, addr, 0);
                        self.b.ins().uextend(types::I64, v)
                    }
                    Builtin::MemLoadI32 => {
                        let v = self.b.ins().load(types::I32, flags, addr, 0);
                        self.b.ins().sextend(types::I64, v)
                    }
                    _ => {
                        let v = self.b.ins().load(types::I32, flags, addr, 0);
                        self.b.ins().uextend(types::I64, v)
                    }
                };
                self.b.ins().jump(merge_blk, &[BlockArg::Value(raw_val)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                self.flush_steps();
                let fref = self.rt_ref(RtHelper::Builtin1, 3, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let at = self.b.ins().ishl_imm(raw, 1);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, at]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                let slow_raw = self.b.ins().sshr_imm(slow_res, 1);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_raw)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                // Pin the address base for the straight-line continuation:
                // reaching the merge proves the access succeeded.
                self.learn_mem_addr_raw(&args[0], raw);
                ProvenEmit::RawInt(self.b.block_params(merge_blk)[0])
            }
            Builtin::MemStore8 | Builtin::MemStore16 | Builtin::MemStore32 | Builtin::MemStore64 => {
                if args.len() != 2 || addr_range.is_none() {
                    return ProvenEmit::NotProven;
                }
                let val_range = self.range_of(&args[1]);
                if val_range.is_none() {
                    return ProvenEmit::NotProven;
                }
                let width: i64 = match b_kind {
                    Builtin::MemStore8 => 1,
                    Builtin::MemStore16 => 2,
                    Builtin::MemStore32 => 4,
                    _ => 8,
                };
                let Some(raw) = self.emit_raw_expr(&args[0]) else {
                    return ProvenEmit::Diverged;
                };
                let Some(raw_val) = self.emit_raw_expr(&args[1]) else {
                    return ProvenEmit::Diverged;
                };
                self.charge_saturated(b_kind, steps);
                // Single unsigned compare against the hoisted saturating
                // limit (exact for every mem_len and raw; see MemLoad above).
                let limit = self.mem_limit_for(width);
                let fast_ok = self
                    .b
                    .ins()
                    .icmp(IntCC::UnsignedLessThan, raw, limit);
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let addr = self.b.ins().iadd(self.mem_base, raw);
                let flags = MemFlags::new();
                match b_kind {
                    Builtin::MemStore8 => {
                        let v = self.b.ins().ireduce(types::I8, raw_val);
                        self.b.ins().store(flags, v, addr, 0);
                    }
                    Builtin::MemStore16 => {
                        let v = self.b.ins().ireduce(types::I16, raw_val);
                        self.b.ins().store(flags, v, addr, 0);
                    }
                    Builtin::MemStore32 => {
                        let v = self.b.ins().ireduce(types::I32, raw_val);
                        self.b.ins().store(flags, v, addr, 0);
                    }
                    _ => {
                        self.b.ins().store(flags, raw_val, addr, 0);
                    }
                }
                let unit_val = self.b.ins().iconst(types::I64, VAL_UNIT as i64);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(unit_val)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                self.flush_steps();
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let at = self.b.ins().ishl_imm(raw, 1);
                let bt = self.b.ins().ishl_imm(raw_val, 1);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, at, bt]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.learn_mem_addr_raw(&args[0], raw);
                ProvenEmit::Tagged(self.b.block_params(merge_blk)[0])
            }
            _ => ProvenEmit::NotProven,
        }
    }

    /// Exclusive-upper-bound for a memory access of `width` bytes:
    /// `mem_len` itself for width 1, else the hoisted
    /// `usub_sat(mem_len, width - 1)`. `raw Ult limit` is exactly
    /// `raw >= 0 && raw + width <= mem_len`.
    #[inline]
    fn mem_limit_for(&self, width: i64) -> cranelift_codegen::ir::Value {
        match width {
            1 => self.mem_len,
            2 => self.mem_limit2,
            4 => self.mem_limit4,
            _ => self.mem_limit8,
        }
    }

    /// Whether `func_id` was already compiled when the current function was
    /// compiled: its `code_table` slot is then known non-zero, so the
    /// null-check + lazy-compile cold block can be skipped (a later compile
    /// can never reset the slot, and a still-uncompiled callee keeps the
    /// checked path).
    #[inline]
    fn is_compiled(&self, func_id: FuncId) -> bool {
        self.compiled_addrs
            .and_then(|addrs| addrs.get(func_id as usize).copied())
            .is_some_and(|addr| addr != 0)
    }

    /// Shared take-steps + builtin-cost charge used by every proven/raw path,
    /// matching the tagged `SaturatedBuiltin` accounting exactly.
    fn charge_saturated(&mut self, b_kind: Builtin, steps: u32) {
        let (b_cpu, b_mem) = cost::builtin_cost(b_kind);
        let total_steps = self.take_steps() + (steps as i64);
        if self.track_budget {
            self.emit_charge_budget(
                total_steps * cost::STEP_CPU + b_cpu,
                total_steps * cost::STEP_MEM + b_mem,
            );
        }
    }

    /// Tail self-recursion from the raw body of a dual loop: re-establish the
    /// header facts inline (guard + unbox per raw param), diverting to the
    /// boxed header on any guard failure. `arg_vals` are tagged.
    fn emit_guarded_header_jump(&mut self, arg_vals: Vec<cranelift_codegen::ir::Value>) {
        let raw_h = self.loop_raw.expect("raw loop header");
        let boxed_h = self.loop_boxed.expect("boxed loop header");
        let specs: Vec<(usize, IntRange)> = arg_vals
            .iter()
            .enumerate()
            .filter_map(|(j, _)| {
                if !self.loop_param_raw.get(j).copied().unwrap_or(false) {
                    return None;
                }
                self.local_ranges.get(j).copied().flatten().map(|inv| (j, inv))
            })
            .collect();
        let tagged_args: Vec<BlockArg> =
            arg_vals.iter().map(|&v| BlockArg::Value(v)).collect();
        // Soundness gate: every raw param must carry its fact at this point;
        // otherwise the boxed header (which accepts anything) is the only
        // sound target.
        for j in 0..arg_vals.len() {
            let want_raw = self.loop_param_raw.get(j).copied().unwrap_or(false);
            let has_fact = self
                .local_ranges
                .get(j)
                .copied()
                .flatten()
                .is_some();
            if want_raw && !has_fact {
                self.b.ins().jump(boxed_h, &tagged_args);
                return;
            }
        }
        if specs.is_empty() {
            self.b.ins().jump(raw_h, &tagged_args);
            return;
        }
        let mut raws: Vec<Option<cranelift_codegen::ir::Value>> = vec![None; arg_vals.len()];
        for (j, inv) in specs {
            let t = arg_vals[j];
            let is_odd = self.b.ins().band_imm(t, 1);
            let is_fix = self.b.ins().icmp_imm(IntCC::Equal, is_odd, 0);
            let raw = self.b.ins().sshr_imm(t, 1);
            let in_lo = self
                .b
                .ins()
                .icmp_imm(IntCC::SignedGreaterThanOrEqual, raw, inv.lo);
            let in_hi =
                self.b.ins().icmp_imm(IntCC::SignedLessThanOrEqual, raw, inv.hi);
            let ok0 = self.b.ins().band(is_fix, in_lo);
            let ok = self.b.ins().band(ok0, in_hi);
            let cont = self.b.create_block();
            self.b.ins().brif(ok, cont, &[], boxed_h, &tagged_args);
            self.b.switch_to_block(cont);
            self.b.seal_block(cont);
            raws[j] = Some(raw);
        }
        let mixed: Vec<BlockArg> = arg_vals
            .iter()
            .enumerate()
            .map(|(j, &t)| BlockArg::Value(raws[j].unwrap_or(t)))
            .collect();
        self.b.ins().jump(raw_h, &mixed);
    }

    fn emit_type_error(&mut self, code: i64) -> Option<cranelift_codegen::ir::Value> {
        let fref = self.rt_ref(RtHelper::TypeError, 2, true);
        let code_v = self.b.ins().iconst(types::I64, code);
        let call = self.b.ins().call(fref, &[self.ctx_val, code_v]);
        let res = self.b.inst_results(call)[0];
        self.b.ins().return_(&[res]);
        None
    }

    fn emit_expr(&mut self, expr: &IrExpr, in_tail: bool) -> Option<cranelift_codegen::ir::Value> {
        match expr {
            IrExpr::Var(v) => {
                self.add_steps(1);
                Some(self.emit_var_ref(*v))
            }
            IrExpr::Fixnum(n) => {
                self.add_steps(1);
                Some(self.b.ins().iconst(types::I64, (*n << 1) as i64))
            }
            IrExpr::Bool(b_val) => {
                self.add_steps(1);
                let raw = if *b_val { VAL_TRUE } else { VAL_FALSE };
                Some(self.b.ins().iconst(types::I64, raw as i64))
            }
            IrExpr::Unit => {
                self.add_steps(1);
                Some(self.b.ins().iconst(types::I64, VAL_UNIT as i64))
            }
            IrExpr::Const(id) => Some(self.emit_const_tagged(*id)),
            IrExpr::Error => {
                self.add_steps(1);
                self.flush_steps();
                let fref = self.rt_ref(RtHelper::Error, 1, true);
                let call = self.b.ins().call(fref, &[self.ctx_val]);
                let res = self.b.inst_results(call)[0];
                self.b.ins().return_(&[res]);
                None
            }
            IrExpr::UnboundVar(_) => {
                self.add_steps(1);
                self.flush_steps();
                self.emit_type_error(7)
            }
            IrExpr::BuiltinVal(b_kind) => {
                self.add_steps(1);
                let fref = self.rt_ref(RtHelper::MakeBuiltin, 2, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid]);
                Some(self.b.inst_results(call)[0])
            }
            IrExpr::MakeClosure { func_id, captures } => {
                let cap_vals: Vec<_> = captures.iter().map(|c| self.emit_var_ref(*c)).collect();
                let bytes = CLOSURE_HEADER_SIZE + cap_vals.len() * 8;
                let ptr = self.emit_bump_alloc(bytes);
                let code_ptr = self.emit_closure_code_ptr(*func_id, true);
                let flags = MemFlags::trusted();
                self.b.ins().store(flags, code_ptr, ptr, 0);
                let meta = ((*func_id as u64) << 32) | (cap_vals.len() as u64);
                let len_v = self.b.ins().iconst(types::I64, meta as i64);
                self.b.ins().store(flags, len_v, ptr, 8);
                for (i, cv) in cap_vals.into_iter().enumerate() {
                    self.b.ins().store(flags, cv, ptr, (CLOSURE_HEADER_SIZE + i * 8) as i32);
                }
                self.add_steps(1);
                Some(self.b.ins().bor_imm(ptr, TAG_CLOSURE as i64))
            }
            IrExpr::MakeDelay { func_id, captures } => {
                let cap_vals: Vec<_> = captures.iter().map(|c| self.emit_var_ref(*c)).collect();
                let bytes = DELAY_HEADER_SIZE + cap_vals.len() * 8;
                let ptr = self.emit_bump_alloc(bytes);
                let code_ptr = self.emit_closure_code_ptr(*func_id, false);
                let flags = MemFlags::trusted();
                self.b.ins().store(flags, code_ptr, ptr, 0);
                let meta = ((*func_id as u64) << 32) | (cap_vals.len() as u64);
                let len_v = self.b.ins().iconst(types::I64, meta as i64);
                self.b.ins().store(flags, len_v, ptr, 8);
                for (i, cv) in cap_vals.into_iter().enumerate() {
                    self.b.ins().store(flags, cv, ptr, (DELAY_HEADER_SIZE + i * 8) as i32);
                }
                self.add_steps(1);
                Some(self.b.ins().bor_imm(ptr, TAG_DELAY as i64))
            }
            IrExpr::Let {
                local,
                rhs,
                body,
                steps,
            } => self.emit_let(*local, rhs, body, *steps, in_tail, false),
            IrExpr::AddSteps { steps, inner } => {
                self.add_steps(*steps as i64);
                self.emit_expr(inner, in_tail)
            }
            IrExpr::Apply { func, arg } => {
                // Z-combinator tail self-call: `Apply(Apply(e, e), next)`
                // with both sides resolving to bottom `Env(0)`.
                if in_tail {
                    if let Some(v) = self.try_emit_zloop(func, arg) {
                        return v;
                    }
                }
                // Direct `Apply(MakeClosure(func_id, captures), arg)`:
                // the callee and its environment are known statically, so
                // skip the `ClosureObj` header allocation, tag check, and
                // indirect code-pointer load entirely. Evaluation order is
                // preserved: capture resolution is pure (no traps, no
                // charges), the `MakeClosure` step (plus any `AddSteps`
                // wrappers) is charged BEFORE `arg` evaluates — exactly
                // like the boxed path, where trapping in `arg` still
                // leaves the closure charge in `pending_steps` — then
                // `arg` runs, the `Apply` charge is flushed, and only the
                // env buffer is allocated. `emit_call_func` performs the
                // error check itself in non-tail position.
                {
                    let mut func_cur = func.as_ref();
                    let mut func_steps = 0i64;
                    while let IrExpr::AddSteps { steps, inner } = func_cur {
                        func_steps += *steps as i64;
                        func_cur = inner;
                    }
                    if let IrExpr::MakeClosure { func_id, captures } = func_cur {
                        let cap_vals: Vec<_> =
                            captures.iter().map(|c| self.emit_var_ref(*c)).collect();
                        self.add_steps(func_steps + 1);
                        let a_val = self.emit_expr(arg, false)?;
                        self.add_steps(2);
                        self.flush_steps();
                        let env_ptr = if cap_vals.is_empty() {
                            self.b.ins().iconst(types::I64, 0)
                        } else {
                            let ep = self.emit_bump_alloc(cap_vals.len() * 8);
                            let flags = MemFlags::trusted();
                            for (idx, cv) in cap_vals.into_iter().enumerate() {
                                self.b.ins().store(flags, cv, ep, (idx * 8) as i32);
                            }
                            ep
                        };
                        let guaranteed = *func_id == self.current_func_id
                            || self.is_compiled(*func_id);
                        if self.lazy_ctx.is_some() && !guaranteed {
                            // Lazy mode: an uncompiled closure's code slot
                            // holds the dispatch trampoline (non-zero), so
                            // `emit_call_func`'s null check can never fire —
                            // and the trampoline would read a closure
                            // header at `env_ptr - 16` that this fast path
                            // deliberately does not build. Resolve the real
                            // callee directly instead (`rt_lazy_compile`
                            // returns the cached address once compiled).
                            let (_, inner_ptr) = self.lazy_ctx.unwrap();
                            let lazy_ref = self.rt_ref(RtHelper::LazyCompile, 2, true);
                            let inner_v = self.b.ins().iconst(types::I64, inner_ptr as i64);
                            let fid_v = self.b.ins().iconst(types::I64, *func_id as i64);
                            let c = self.b.ins().call(lazy_ref, &[inner_v, fid_v]);
                            let fn_ptr = self.b.inst_results(c)[0];
                            if in_tail {
                                self.b.ins().return_call_indirect(
                                    self.closure_sig_ref,
                                    fn_ptr,
                                    &[self.ctx_val, env_ptr, a_val],
                                );
                                return None;
                            }
                            let call = self.b.ins().call_indirect(
                                self.closure_sig_ref,
                                fn_ptr,
                                &[self.ctx_val, env_ptr, a_val],
                            );
                            let res = self.b.inst_results(call)[0];
                            self.emit_err_check(res);
                            return Some(res);
                        }
                        return self.emit_call_func(
                            *func_id,
                            self.closure_sig_ref,
                            Some(true),
                            None,
                            &[self.ctx_val, env_ptr, a_val],
                            in_tail,
                            guaranteed,
                        );
                    }
                }
                let f_val = self.emit_expr(func, false)?;
                let a_val = self.emit_expr(arg, false)?;
                self.add_steps(2);
                self.flush_steps();
                self.emit_apply_vals(f_val, a_val, in_tail)
            }
            IrExpr::Force { expr } => {
                // Join-point force: a single jump to the shared block. The
                // eligibility walk guarantees tail position (any mismatch
                // falls through to the boxed path, which fails loudly on
                // the unbound join local instead of miscompiling).
                if let IrExpr::Var(vr) = expr.as_ref() {
                    let bottom = match self.resolve_var(*vr) {
                        VarRef::Local(m) => Some(m),
                        VarRef::Env(_) => None,
                    };
                    if let Some(idx) = bottom.and_then(|m| {
                        self.join_delays.iter().position(|j| j.bottom_local == m)
                    }) {
                        if in_tail {
                            // Mirror the heap path exactly: evaluating the
                            // variable costs 1 step, the `Force` itself 2.
                            self.add_steps(1 + 2);
                            self.flush_steps();
                            let jb = match self.join_delays[idx].join_blk {
                                Some(blk) => blk,
                                None => {
                                    let blk = self.b.create_block();
                                    self.join_delays[idx].join_blk = Some(blk);
                                    blk
                                }
                            };
                            self.join_delays[idx].used = true;
                            self.b.ins().jump(jb, &[]);
                            return None;
                        }
                    }
                }
                let d_val = self.emit_expr(expr, false)?;
                self.add_steps(2);
                self.flush_steps();
                self.emit_force_val(d_val, in_tail)
            }
            IrExpr::SaturatedBuiltin {
                builtin,
                args,
                steps,
            } => {
                // Proven-fixnum fast path: branchless (or single-guard) raw
                // evaluation, re-tagged for the ABI.
                match self.emit_proven_saturated(*builtin, args, *steps) {
                    ProvenEmit::RawInt(raw) => {
                        return Some(self.b.ins().ishl_imm(raw, 1));
                    }
                    ProvenEmit::Tagged(v) => {
                        return Some(v);
                    }
                    ProvenEmit::Diverged => return None,
                    ProvenEmit::NotProven => {}
                }
                let mut arg_vals = Vec::with_capacity(args.len());
                for a in args {
                    arg_vals.push(self.emit_expr(a, false)?);
                }
                let (b_cpu, b_mem) = cost::builtin_cost(*builtin);
                let total_steps = self.take_steps() + (*steps as i64);
                if self.track_budget {
                    self.emit_charge_budget(
                        total_steps * cost::STEP_CPU + b_cpu,
                        total_steps * cost::STEP_MEM + b_mem,
                    );
                }
                let res = self.emit_saturated_builtin(*builtin, &arg_vals);
                // Flow-sensitive learning: a successful `MemLoad*` /
                // `MemStore*` (any error diverts to the error block, so
                // reaching here proves the access succeeded) pins the
                // address base as a dominating fixnum fact for the
                // straight-line continuation.
                match builtin {
                    Builtin::MemLoadI8
                    | Builtin::MemLoadU8
                    | Builtin::MemLoadI16
                    | Builtin::MemLoadU16
                    | Builtin::MemLoadI32
                    | Builtin::MemLoadU32
                    | Builtin::MemLoadI64
                    | Builtin::MemStore8
                    | Builtin::MemStore16
                    | Builtin::MemStore32
                    | Builtin::MemStore64 => {
                        if let Some(addr_expr) = args.first() {
                            self.learn_mem_addr(addr_expr, arg_vals[0]);
                        }
                    }
                    _ => {}
                }
                Some(res)
            }
            IrExpr::IfThenElse {
                cond,
                then_branch,
                else_branch,
                steps,
            } => {
                // Fused integer-comparison branch: no `Bool` value, no tag
                // diamond, no error block. Proven sound by the operand facts.
                let fused_pred = match self.raw_condition(cond, true) {
                    CondEmit::Pred(pred) => Some((pred, 0i64, 0i64)),
                    CondEmit::FusedIf01 {
                        pred,
                        then_steps,
                        else_steps,
                    } => Some((pred, then_steps, else_steps)),
                    CondEmit::Diverged => return None,
                    CondEmit::NotProven => None,
                };
                if let Some((pred, then_side_steps, else_side_steps)) = fused_pred {
                    let (b_cpu, b_mem) = cost::builtin_cost(Builtin::IfThenElse);
                    let total_steps = self.take_steps() + (*steps as i64);
                    if self.track_budget {
                        self.emit_charge_budget(
                            total_steps * cost::STEP_CPU + b_cpu,
                            total_steps * cost::STEP_MEM + b_mem,
                        );
                    }
                    let then_blk = self.b.create_block();
                    let else_blk = self.b.create_block();
                    let merge_blk = if !in_tail {
                        let blk = self.b.create_block();
                        self.b.append_block_param(blk, types::I64);
                        Some(blk)
                    } else {
                        None
                    };
                    self.b.ins().brif(pred, then_blk, &[], else_blk, &[]);
                    // Flow-sensitive facts are path-local: save across the
                    // fork so facts learned in one arm never leak into the
                    // other arm or the merge point.
                    let flow_snap = self.save_flow();
                    self.b.switch_to_block(then_blk);
                    self.b.seal_block(then_blk);
                    self.add_steps(then_side_steps);
                    let mut merged = false;
                    if let Some(v) = self.emit_expr(then_branch, in_tail) {
                        self.flush_steps();
                        if let Some(mb) = merge_blk {
                            self.b.ins().jump(mb, &[BlockArg::Value(v)]);
                            merged = true;
                        } else {
                            self.b.ins().return_(&[v]);
                        }
                    }
                    self.restore_flow(&flow_snap);
                    self.b.switch_to_block(else_blk);
                    self.b.seal_block(else_blk);
                    self.add_steps(else_side_steps);
                    if let Some(v) = self.emit_expr(else_branch, in_tail) {
                        self.flush_steps();
                        if let Some(mb) = merge_blk {
                            self.b.ins().jump(mb, &[BlockArg::Value(v)]);
                            merged = true;
                        } else {
                            self.b.ins().return_(&[v]);
                        }
                    }
                    self.restore_flow(&flow_snap);
                    if let (Some(mb), true) = (merge_blk, merged) {
                        self.b.switch_to_block(mb);
                        self.b.seal_block(mb);
                        return Some(self.b.block_params(mb)[0]);
                    } else {
                        return None;
                    }
                }
                let c_val = self.emit_expr(cond, false)?;
                let (b_cpu, b_mem) = cost::builtin_cost(Builtin::IfThenElse);
                let total_steps = self.take_steps() + (*steps as i64);
                if self.track_budget {
                    self.emit_charge_budget(
                        total_steps * cost::STEP_CPU + b_cpu,
                        total_steps * cost::STEP_MEM + b_mem,
                    );
                }
                let is_true = self.b.ins().icmp_imm(IntCC::Equal, c_val, VAL_TRUE as i64);
                let then_blk = self.b.create_block();
                let check_false_blk = self.b.create_block();
                let else_blk = self.b.create_block();
                let err_blk = self.b.create_block();
                let merge_blk = if !in_tail {
                    let blk = self.b.create_block();
                    self.b.append_block_param(blk, types::I64);
                    Some(blk)
                } else {
                    None
                };

                self.b.ins().brif(is_true, then_blk, &[], check_false_blk, &[]);

                self.b.switch_to_block(check_false_blk);
                self.b.seal_block(check_false_blk);
                let is_false = self.b.ins().icmp_imm(IntCC::Equal, c_val, VAL_FALSE as i64);
                self.b.ins().brif(is_false, else_blk, &[], err_blk, &[]);

                self.b.switch_to_block(err_blk);
                self.b.seal_block(err_blk);
                self.emit_type_error(1);

                let flow_snap = self.save_flow();
                self.b.switch_to_block(then_blk);
                self.b.seal_block(then_blk);
                let then_res = self.emit_expr(then_branch, in_tail);
                let mut merged = false;
                if let Some(v) = then_res {
                    self.flush_steps();
                    if let Some(mb) = merge_blk {
                        self.b.ins().jump(mb, &[BlockArg::Value(v)]);
                        merged = true;
                    } else {
                        self.b.ins().return_(&[v]);
                    }
                }

                self.restore_flow(&flow_snap);
                self.b.switch_to_block(else_blk);
                self.b.seal_block(else_blk);
                let else_res = self.emit_expr(else_branch, in_tail);
                if let Some(v) = else_res {
                    self.flush_steps();
                    if let Some(mb) = merge_blk {
                        self.b.ins().jump(mb, &[BlockArg::Value(v)]);
                        merged = true;
                    } else {
                        self.b.ins().return_(&[v]);
                    }
                }
                self.restore_flow(&flow_snap);

                if let (Some(mb), true) = (merge_blk, merged) {
                    self.b.switch_to_block(mb);
                    self.b.seal_block(mb);
                    Some(self.b.block_params(mb)[0])
                } else {
                    None
                }
            }
            IrExpr::ChooseList {
                list,
                nil_branch,
                cons_branch,
                steps,
            } => {
                let l_val = self.emit_expr(list, false)?;
                let (b_cpu, b_mem) = cost::builtin_cost(Builtin::ChooseList);
                let total_steps = self.take_steps() + (*steps as i64);
                if self.track_budget {
                    self.emit_charge_budget(
                        total_steps * cost::STEP_CPU + b_cpu,
                        total_steps * cost::STEP_MEM + b_mem,
                    );
                }

                let tag = self.b.ins().band_imm(l_val, TAG_MASK as i64);
                let is_heap = self.b.ins().icmp_imm(IntCC::Equal, tag, TAG_HEAP as i64);
                let check_hdr_blk = self.b.create_block();
                let check_head_blk = self.b.create_block();
                let nil_blk = self.b.create_block();
                let cons_blk = self.b.create_block();
                let err_blk = self.b.create_block();
                let merge_blk = if !in_tail {
                    let blk = self.b.create_block();
                    self.b.append_block_param(blk, types::I64);
                    Some(blk)
                } else {
                    None
                };

                self.b.ins().brif(is_heap, check_hdr_blk, &[], err_blk, &[]);

                self.b.switch_to_block(check_hdr_blk);
                self.b.seal_block(check_hdr_blk);
                let obj_ptr = self.b.ins().iadd_imm(l_val, -(TAG_HEAP as i64));
                let flags = MemFlags::trusted();
                let hdr = self.b.ins().load(types::I64, flags, obj_ptr, 0);
                let is_list = self.b.ins().icmp_imm(IntCC::Equal, hdr, HEAP_LIST as i64);
                self.b.ins().brif(is_list, check_head_blk, &[], err_blk, &[]);

                self.b.switch_to_block(check_head_blk);
                self.b.seal_block(check_head_blk);
                let head_off = std::mem::offset_of!(ListObj, head) as i32;
                let head_ptr = self.b.ins().load(types::I64, flags, obj_ptr, head_off);
                let is_nil = self.b.ins().icmp_imm(IntCC::Equal, head_ptr, 0);
                self.b.ins().brif(is_nil, nil_blk, &[], cons_blk, &[]);

                self.b.switch_to_block(err_blk);
                self.b.seal_block(err_blk);
                self.emit_type_error(2);

                let flow_snap = self.save_flow();
                let mut merged = false;
                self.b.switch_to_block(nil_blk);
                self.b.seal_block(nil_blk);
                if let Some(v) = self.emit_expr(nil_branch, in_tail) {
                    self.flush_steps();
                    if let Some(mb) = merge_blk {
                        self.b.ins().jump(mb, &[BlockArg::Value(v)]);
                        merged = true;
                    } else {
                        self.b.ins().return_(&[v]);
                    }
                }

                self.restore_flow(&flow_snap);
                self.b.switch_to_block(cons_blk);
                self.b.seal_block(cons_blk);
                if let Some(v) = self.emit_expr(cons_branch, in_tail) {
                    self.flush_steps();
                    if let Some(mb) = merge_blk {
                        self.b.ins().jump(mb, &[BlockArg::Value(v)]);
                        merged = true;
                    } else {
                        self.b.ins().return_(&[v]);
                    }
                }
                self.restore_flow(&flow_snap);

                if let (Some(mb), true) = (merge_blk, merged) {
                    self.b.switch_to_block(mb);
                    self.b.seal_block(mb);
                    Some(self.b.block_params(mb)[0])
                } else {
                    None
                }
            }
            IrExpr::Constr { tag, fields } => {
                let mut field_vals = Vec::with_capacity(fields.len());
                for f in fields {
                    field_vals.push(self.emit_expr(f, false)?);
                }
                self.add_steps(1);
                let bytes = CONSTR_HEADER_SIZE + field_vals.len() * 8;
                let ptr = self.emit_bump_alloc(bytes);
                let flags = MemFlags::trusted();
                let hdr = self.b.ins().iconst(types::I64, HEAP_CONSTR as i64);
                let tag_v = self.b.ins().iconst(types::I64, *tag as i64);
                let len_v = self.b.ins().iconst(types::I64, field_vals.len() as i64);
                self.b.ins().store(flags, hdr, ptr, 0);
                self.b.ins().store(flags, tag_v, ptr, 8);
                self.b.ins().store(flags, len_v, ptr, 16);
                for (i, fv) in field_vals.into_iter().enumerate() {
                    self.b.ins().store(flags, fv, ptr, (CONSTR_HEADER_SIZE + i * 8) as i32);
                }
                Some(self.b.ins().bor_imm(ptr, TAG_HEAP as i64))
            }
            IrExpr::Case {
                scrutinee,
                branches,
            } => {
                let (obj_ptr, fields_len, merge_blk, branch_blks) =
                    self.emit_case_prologue(scrutinee, branches.len(), in_tail)?;
                let mut any_merged = false;
                let flow_snap = self.save_flow();
                for (branch, bblk) in branches.iter().zip(branch_blks.into_iter()) {
                    self.b.switch_to_block(bblk);
                    self.b.seal_block(bblk);

                    if let Some(direct) = &branch.direct {
                        let k = direct.arity as i64;
                        let eq_k = self.b.ins().icmp_imm(IntCC::Equal, fields_len, k);
                        let direct_blk = self.b.create_block();
                        let fallback_blk = self.b.create_block();
                        self.b.ins().brif(eq_k, direct_blk, &[], fallback_blk, &[]);

                        self.b.switch_to_block(direct_blk);
                        self.b.seal_block(direct_blk);
                        if let Some(merged) =
                            self.try_inline_direct(direct, obj_ptr, in_tail, merge_blk)
                        {
                            any_merged |= merged;
                        } else {
                            self.add_steps(2 * k);
                            self.flush_steps();

                            let env_ptr = self.emit_env_alloc(&direct.captures);
                            let fields_ptr =
                                self.b.ins().iadd_imm(obj_ptr, CONSTR_HEADER_SIZE as i64);
                            let direct_compiled = self.is_compiled(direct.func_id);
                            if let Some(res) = self.emit_call_func(
                                direct.func_id,
                                self.closure_sig_ref,
                                Some(true),
                                None,
                                &[self.ctx_val, env_ptr, fields_ptr],
                                in_tail,
                                direct_compiled,
                            ) {
                                let mb = merge_blk.unwrap();
                                self.b.ins().jump(mb, &[BlockArg::Value(res)]);
                                any_merged = true;
                            }
                        }

                        // The direct and fallback arms are mutually exclusive.
                        self.restore_flow(&flow_snap);
                        self.b.switch_to_block(fallback_blk);
                        self.b.seal_block(fallback_blk);
                        if self.emit_case_fallback(&branch.fallback, obj_ptr, fields_len, in_tail, merge_blk) {
                            any_merged = true;
                        }
                    } else if self.emit_case_fallback(&branch.fallback, obj_ptr, fields_len, in_tail, merge_blk) {
                        any_merged = true;
                    }
                    // Branches are mutually exclusive: reset for the next one.
                    self.restore_flow(&flow_snap);
                }
                self.restore_flow(&flow_snap);

                if let (Some(mb), true) = (merge_blk, any_merged) {
                    self.b.switch_to_block(mb);
                    self.b.seal_block(mb);
                    Some(self.b.block_params(mb)[0])
                } else {
                    None
                }
            }
            IrExpr::InlineCase {
                scrutinee,
                branches,
            } => {
                let (obj_ptr, fields_len, merge_blk, branch_blks) =
                    self.emit_case_prologue(scrutinee, branches.len(), in_tail)?;
                let flags = MemFlags::trusted();
                let mut any_merged = false;
                let flow_snap = self.save_flow();
                for (branch, bblk) in branches.iter().zip(branch_blks.into_iter()) {
                    self.b.switch_to_block(bblk);
                    self.b.seal_block(bblk);

                    let k = branch.field_locals.len() as i64;
                    let eq_k = self.b.ins().icmp_imm(IntCC::Equal, fields_len, k);
                    let direct_blk = self.b.create_block();
                    let fallback_blk = self.b.create_block();
                    self.b.ins().brif(eq_k, direct_blk, &[], fallback_blk, &[]);

                    self.b.switch_to_block(direct_blk);
                    self.b.seal_block(direct_blk);
                    // Field locals name the current emission scope: inside
                    // an inlined body they must go through `map_local`
                    // (reads via `Var` already do), or the field value
                    // lands in the caller's like-numbered slot. The bound
                    // slots hold fresh heap field values, so any proven
                    // range/delay/add-origin/flow facts for them are saved
                    // and cleared while the body emits, then restored.
                    let mut saved_facts: Vec<(
                        LocalId,
                        Option<IntRange>,
                        Option<FuncId>,
                        Option<(VarRef, i64)>,
                        Option<cranelift_codegen::ir::Value>,
                        Option<IntRange>,
                    )> = Vec::with_capacity(branch.field_locals.len());
                    if k > 0 {
                        self.add_steps(2 * k);
                        for (j, &loc) in branch.field_locals.iter().enumerate() {
                            let fv = self.b.ins().load(
                                types::I64,
                                flags,
                                obj_ptr,
                                (CONSTR_HEADER_SIZE + j * 8) as i32,
                            );
                            let mapped = self.map_local(loc);
                            self.b.def_var(self.locals[mapped as usize], fv);
                            saved_facts.push((
                                mapped,
                                self.local_ranges[mapped as usize],
                                self.local_delay_func[mapped as usize],
                                self.local_add_origin[mapped as usize],
                                self.flow_raw.get(mapped as usize).copied().flatten(),
                                self.flow_rng.get(mapped as usize).copied().flatten(),
                            ));
                            self.local_ranges[mapped as usize] = None;
                            self.local_delay_func[mapped as usize] = None;
                            self.local_add_origin[mapped as usize] = None;
                            if (mapped as usize) < self.flow_raw.len() {
                                self.flow_raw[mapped as usize] = None;
                            }
                            if (mapped as usize) < self.flow_rng.len() {
                                self.flow_rng[mapped as usize] = None;
                            }
                        }
                    }
                    let body_val = self.emit_expr(&branch.body, in_tail);
                    for (mapped, range, delay, add_origin, raw, rng) in
                        saved_facts.into_iter().rev()
                    {
                        self.local_ranges[mapped as usize] = range;
                        self.local_delay_func[mapped as usize] = delay;
                        self.local_add_origin[mapped as usize] = add_origin;
                        if (mapped as usize) < self.flow_raw.len() {
                            self.flow_raw[mapped as usize] = raw;
                        }
                        if (mapped as usize) < self.flow_rng.len() {
                            self.flow_rng[mapped as usize] = rng;
                        }
                    }
                    if let Some(v) = body_val {
                        self.flush_steps();
                        if let Some(mb) = merge_blk {
                            self.b.ins().jump(mb, &[BlockArg::Value(v)]);
                            any_merged = true;
                        } else {
                            self.b.ins().return_(&[v]);
                        }
                    }

                    // The body and fallback arms are mutually exclusive.
                    self.restore_flow(&flow_snap);
                    self.b.switch_to_block(fallback_blk);
                    self.b.seal_block(fallback_blk);
                    if let Some(fb) = &branch.fallback {
                        if self.emit_case_fallback(fb, obj_ptr, fields_len, in_tail, merge_blk) {
                            any_merged = true;
                        }
                    } else {
                        self.emit_type_error(4);
                    }
                    self.restore_flow(&flow_snap);
                }
                self.restore_flow(&flow_snap);

                if let (Some(mb), true) = (merge_blk, any_merged) {
                    self.b.switch_to_block(mb);
                    self.b.seal_block(mb);
                    Some(self.b.block_params(mb)[0])
                } else {
                    None
                }
            }
            IrExpr::CallCaseTarget {
                func_id,
                env_captures,
                arg_vars,
            } => {
                self.flush_steps();
                let flags = MemFlags::trusted();
                let env_ptr = self.emit_env_alloc(env_captures);
                let arg_vals: Vec<_> = arg_vars.iter().map(|v| self.emit_var_ref(*v)).collect();
                let fields_ptr = self.emit_bump_alloc(arg_vals.len() * 8);
                for (idx, av) in arg_vals.into_iter().enumerate() {
                    self.b.ins().store(flags, av, fields_ptr, (idx * 8) as i32);
                }
                let case_target_compiled = self.is_compiled(*func_id);
                self.emit_call_func(
                    *func_id,
                    self.closure_sig_ref,
                    Some(true),
                    None,
                    &[self.ctx_val, env_ptr, fields_ptr],
                    in_tail,
                    case_target_compiled,
                )
            }
            IrExpr::LoopContinue { args, steps } => {
                // Dual-loop direct header jumps: raw params travel unboxed,
                // tagged params travel tagged, matching the header convention
                // (backedge preservation is the loop invariant itself).
                if self.loop_raw.is_some() {
                    let mut arg_vals = Vec::with_capacity(args.len());
                    for (j, a) in args.iter().enumerate() {
                        let raw_param =
                            self.in_raw_loop && self.loop_param_raw.get(j).copied().unwrap_or(false);
                        if raw_param {
                            arg_vals.push(self.emit_raw_expr(a)?);
                        } else {
                            arg_vals.push(self.emit_expr(a, false)?);
                        }
                    }
                    self.add_steps(*steps as i64);
                    self.flush_steps();
                    let target = if self.in_raw_loop {
                        self.loop_raw.expect("raw loop header")
                    } else {
                        self.loop_boxed.expect("boxed loop header")
                    };
                    let bargs: Vec<BlockArg> =
                        arg_vals.into_iter().map(BlockArg::Value).collect();
                    self.b.ins().jump(target, &bargs);
                    return None;
                }
                let mut arg_vals = Vec::with_capacity(args.len());
                for a in args {
                    arg_vals.push(self.emit_expr(a, false)?);
                }
                self.add_steps(*steps as i64);
                self.flush_steps();
                let lh = self.loop_single.expect("LoopContinue outside Loop");
                let bargs: Vec<BlockArg> = arg_vals.into_iter().map(BlockArg::Value).collect();
                self.b.ins().jump(lh, &bargs);
                None
            }
            IrExpr::CallLoop {
                func_id,
                env_captures,
                self_call,
                args,
                steps,
            } => {
                // Tail self-recursion inside a dual loop jumps to the headers
                // directly (raw body guards+unboxes; boxed body jumps tagged),
                // skipping the indirect call entirely.
                if *self_call
                    && *func_id == self.current_func_id
                    && self.loop_raw.is_some()
                    && in_tail
                {
                    let mut arg_vals = Vec::with_capacity(args.len());
                    for a in args {
                        arg_vals.push(self.emit_expr(a, false)?);
                    }
                    self.add_steps(*steps as i64);
                    self.flush_steps();
                    if self.in_raw_loop {
                        self.emit_guarded_header_jump(arg_vals);
                    } else {
                        let target =
                            self.loop_boxed.expect("boxed loop header");
                        let bargs: Vec<BlockArg> =
                            arg_vals.into_iter().map(BlockArg::Value).collect();
                        self.b.ins().jump(target, &bargs);
                    }
                    return None;
                }
                let mut arg_vals = Vec::with_capacity(args.len());
                for a in args {
                    arg_vals.push(self.emit_expr(a, false)?);
                }
                self.add_steps(*steps as i64);
                self.flush_steps();
                let env_ptr = if *self_call {
                    self.env_val
                } else {
                    self.emit_env_alloc(env_captures)
                };
                let arity = arg_vals.len();
                let sig_ref = self.loop_sig_ref(arity);
                let mut call_args = Vec::with_capacity(2 + arity);
                call_args.push(self.ctx_val);
                call_args.push(env_ptr);
                call_args.extend(arg_vals);
                let loop_compiled =
                    *func_id == self.current_func_id || self.is_compiled(*func_id);
                self.emit_call_func(
                    *func_id,
                    sig_ref,
                    None,
                    Some(arity),
                    &call_args,
                    in_tail,
                    loop_compiled,
                )
            }
        }
    }

    /// Inline a single-use `Case.direct` target body into its branch fast path.
    ///
    /// Replaces the env-alloc + indirect call with the target body emitted
    /// straight-line: field values load into fresh caller locals, captures
    /// resolve directly to caller slots (no `Env` array is built), and budget
    /// accounting is unchanged (the `2 * arity` step charge + flush still run
    /// before the body, which keeps its own internal charges).
    ///
    /// The body always emits in non-tail position: a `CaseTarget` body may
    /// end in a `Tail`-convention `return_call` whose signature need not match
    /// the caller's (`Loop`/`Entry`/`Delay`), and call-then-return is
    /// semantically identical to the tail call it replaces.
    ///
    /// Returns `None` when the target is missing, too large, or a
    /// depth/growth cap is hit — the caller keeps the existing checked
    /// indirect call (fail-closed). Otherwise returns whether a value reached
    /// the outer merge block (`false` when the body diverged or the outer
    /// position is tail).
    fn try_inline_direct(
        &mut self,
        direct: &DirectCaseTarget,
        obj_ptr: cranelift_codegen::ir::Value,
        in_tail: bool,
        outer_merge: Option<cranelift_codegen::ir::Block>,
    ) -> Option<bool> {
        if self.inline_module.is_none() || self.inline_stack.len() >= MAX_INLINE_DEPTH {
            return None;
        }
        // Scope the module borrow: the body is cloned so emission below can
        // freely reborrow `self`.
        let (body, num_locals, arity) = {
            let module = self.inline_module.unwrap();
            let target = direct_target(module, direct.func_id)?;
            let ScanOutcome::Inline { nodes } = inline_eligible(target) else {
                return None;
            };
            if self.inlined_nodes + nodes > MAX_INLINE_GROWTH {
                return None;
            }
            if direct.captures.len() != target.env_len as usize
                || (target.num_locals as usize) < direct.arity
            {
                return None;
            }
            self.inlined_nodes += nodes;
            (target.body.clone(), target.num_locals, direct.arity)
        };
        // Pre-resolve captures through any active outer frame so the new
        // frame's `env_map` always names bottom-scope (real caller) slots.
        let (outer_local_map, outer_env_map) = match self.inline_stack.last() {
            Some(f) => (Some(f.local_map.as_slice()), Some(f.env_map.as_slice())),
            None => (None, None),
        };
        let env_map: Vec<VarRef> = direct
            .captures
            .iter()
            .map(|c| resolve_capture(*c, outer_local_map, outer_env_map))
            .collect();
        // Caller-proven facts for the callee's `Env` slots, taken at the
        // call site (emission scope, before frame push).
        let env_ranges: Vec<Option<IntRange>> = direct
            .captures
            .iter()
            .map(|c| self.range_of_varref(*c))
            .collect();
        // Fresh bottom-scope locals for every callee local. Field params
        // (`0..arity`) are defined by the caller below; the rest start with
        // no range fact, so no caller proof can leak into the callee.
        let base = self.locals.len();
        for _ in 0..num_locals {
            self.locals.push(self.b.declare_var(types::I64));
            self.local_ranges.push(None);
            self.local_delay_func.push(None);
            self.local_add_origin.push(None);
        }
        let local_map: Vec<LocalId> = (0..num_locals).map(|j| (base + j as usize) as LocalId).collect();
        self.add_steps(2 * arity as i64);
        self.flush_steps();
        let fields_ptr = self
            .b
            .ins()
            .iadd_imm(obj_ptr, CONSTR_HEADER_SIZE as i64);
        let flags = MemFlags::trusted();
        for j in 0..arity {
            let fv = self
                .b
                .ins()
                .load(types::I64, flags, fields_ptr, (j * 8) as i32);
            self.b.def_var(self.locals[local_map[j] as usize], fv);
        }
        self.inline_stack.push(InlineFrame {
            local_map,
            env_map,
            env_ranges,
        });
        let body_val = self.emit_expr(&body, false);
        self.inline_stack.pop();
        let Some(v) = body_val else {
            // Body diverged (returned inside or trapped): nothing to merge.
            return Some(false);
        };
        self.flush_steps();
        // Parity with the outlined call path, which rejects a `VAL_ERR`
        // result before merging.
        self.emit_err_check(v);
        if in_tail {
            self.b.ins().return_(&[v]);
            Some(false)
        } else if let Some(mb) = outer_merge {
            self.b.ins().jump(mb, &[BlockArg::Value(v)]);
            Some(true)
        } else {
            self.b.ins().return_(&[v]);
            Some(false)
        }
    }

    fn emit_case_prologue(
        &mut self,
        scrutinee: &IrExpr,
        n_branches: usize,
        in_tail: bool,
    ) -> Option<(
        cranelift_codegen::ir::Value,
        cranelift_codegen::ir::Value,
        Option<cranelift_codegen::ir::Block>,
        Vec<cranelift_codegen::ir::Block>,
    )> {
        let s_val = self.emit_expr(scrutinee, false)?;
        self.add_steps(1);
        self.flush_steps();

        let tag = self.b.ins().band_imm(s_val, TAG_MASK as i64);
        let is_heap = self.b.ins().icmp_imm(IntCC::Equal, tag, TAG_HEAP as i64);
        let check_hdr_blk = self.b.create_block();
        let coerce_blk = self.b.create_block();
        let dispatch_blk = self.b.create_block();
        self.b.append_block_param(dispatch_blk, types::I64);
        let err_oob = self.b.create_block();

        self.b.ins().brif(is_heap, check_hdr_blk, &[], coerce_blk, &[]);

        self.b.switch_to_block(check_hdr_blk);
        self.b.seal_block(check_hdr_blk);
        let fast_ptr = self.b.ins().iadd_imm(s_val, -(TAG_HEAP as i64));
        let flags = MemFlags::trusted();
        let hdr = self.b.ins().load(types::I64, flags, fast_ptr, 0);
        let is_constr = self.b.ins().icmp_imm(IntCC::Equal, hdr, HEAP_CONSTR as i64);
        self.b.ins().brif(
            is_constr,
            dispatch_blk,
            &[BlockArg::Value(fast_ptr)],
            coerce_blk,
            &[],
        );

        self.b.switch_to_block(coerce_blk);
        self.b.seal_block(coerce_blk);
        let coerce_ref = self.rt_ref(RtHelper::CaseCoerce, 3, true);
        let n_branches_v = self.b.ins().iconst(types::I64, n_branches as i64);
        let call = self.b.ins().call(coerce_ref, &[self.ctx_val, s_val, n_branches_v]);
        let coerced_val = self.b.inst_results(call)[0];
        self.emit_err_check(coerced_val);
        let coerced_ptr = self.b.ins().iadd_imm(coerced_val, -(TAG_HEAP as i64));
        self.b.ins().jump(dispatch_blk, &[BlockArg::Value(coerced_ptr)]);

        self.b.switch_to_block(dispatch_blk);
        self.b.seal_block(dispatch_blk);
        let obj_ptr = self.b.block_params(dispatch_blk)[0];

        if n_branches == 0 {
            self.emit_type_error(4);
            return None;
        }

        let ctor_tag = self.b.ins().load(types::I64, flags, obj_ptr, 8);
        let fields_len = self.b.ins().load(types::I64, flags, obj_ptr, 16);

        let merge_blk = if !in_tail {
            let blk = self.b.create_block();
            self.b.append_block_param(blk, types::I64);
            Some(blk)
        } else {
            None
        };

        let mut branch_blks = Vec::with_capacity(n_branches);
        for _ in 0..n_branches {
            branch_blks.push(self.b.create_block());
        }

        for (i, bblk) in branch_blks.iter().enumerate() {
            let is_i = self.b.ins().icmp_imm(IntCC::Equal, ctor_tag, i as i64);
            let next_chk = if i + 1 < n_branches {
                self.b.create_block()
            } else {
                err_oob
            };
            self.b.ins().brif(is_i, *bblk, &[], next_chk, &[]);
            if i + 1 < n_branches {
                self.b.switch_to_block(next_chk);
                self.b.seal_block(next_chk);
            }
        }

        self.b.switch_to_block(err_oob);
        self.b.seal_block(err_oob);
        self.emit_type_error(4);

        Some((obj_ptr, fields_len, merge_blk, branch_blks))
    }

    fn emit_case_fallback(
        &mut self,
        fallback_expr: &IrExpr,
        obj_ptr: cranelift_codegen::ir::Value,
        fields_len: cranelift_codegen::ir::Value,
        in_tail: bool,
        merge_blk: Option<cranelift_codegen::ir::Block>,
    ) -> bool {
        let Some(b_val) = self.emit_expr(fallback_expr, false) else {
            return false;
        };
        self.flush_steps();
        let is_zero = self.b.ins().icmp_imm(IntCC::Equal, fields_len, 0);
        let zero_blk = self.b.create_block();
        let loop_head = self.b.create_block();
        self.b.append_block_param(loop_head, types::I64); // idx
        self.b.append_block_param(loop_head, types::I64); // cur_fn

        let zero_idx = self.b.ins().iconst(types::I64, 0);
        self.b.ins().brif(
            is_zero,
            zero_blk,
            &[],
            loop_head,
            &[BlockArg::Value(zero_idx), BlockArg::Value(b_val)],
        );

        let mut merged = false;
        self.b.switch_to_block(zero_blk);
        self.b.seal_block(zero_blk);
        if in_tail {
            self.b.ins().return_(&[b_val]);
        } else if let Some(mb) = merge_blk {
            self.b.ins().jump(mb, &[BlockArg::Value(b_val)]);
            merged = true;
        }

        // Loop body
        self.b.switch_to_block(loop_head);
        let idx_v = self.b.block_params(loop_head)[0];
        let cur_fn = self.b.block_params(loop_head)[1];
        let fields_base = self.b.ins().iadd_imm(obj_ptr, CONSTR_HEADER_SIZE as i64);
        let off = self.b.ins().imul_imm(idx_v, 8);
        let field_addr = self.b.ins().iadd(fields_base, off);
        let arg_val = self.b.ins().load(types::I64, MemFlags::trusted(), field_addr, 0);
        if self.track_budget {
            self.emit_charge_budget(cost::STEP_CPU, cost::STEP_MEM);
        }
        let next_idx = self.b.ins().iadd_imm(idx_v, 1);
        let is_last = self.b.ins().icmp(IntCC::Equal, next_idx, fields_len);

        if in_tail {
            let tail_blk = self.b.create_block();
            let step_blk = self.b.create_block();
            self.b.ins().brif(is_last, tail_blk, &[], step_blk, &[]);

            self.b.switch_to_block(tail_blk);
            self.b.seal_block(tail_blk);
            self.emit_apply_vals(cur_fn, arg_val, true);

            self.b.switch_to_block(step_blk);
            self.b.seal_block(step_blk);
            if let Some(next_fn) = self.emit_apply_vals(cur_fn, arg_val, false) {
                self.b.ins().jump(
                    loop_head,
                    &[BlockArg::Value(next_idx), BlockArg::Value(next_fn)],
                );
            }
        } else {
            if let Some(next_fn) = self.emit_apply_vals(cur_fn, arg_val, false) {
                let mb = merge_blk.unwrap();
                self.b.ins().brif(
                    is_last,
                    mb,
                    &[BlockArg::Value(next_fn)],
                    loop_head,
                    &[BlockArg::Value(next_idx), BlockArg::Value(next_fn)],
                );
                merged = true;
            }
        }

        self.b.seal_block(loop_head);
        merged
    }

    fn emit_apply_vals(
        &mut self,
        f_val: cranelift_codegen::ir::Value,
        a_val: cranelift_codegen::ir::Value,
        in_tail: bool,
    ) -> Option<cranelift_codegen::ir::Value> {
        let tag = self.b.ins().band_imm(f_val, TAG_MASK as i64);
        let is_closure = self.b.ins().icmp_imm(IntCC::Equal, tag, TAG_CLOSURE as i64);

        let fast_blk = self.b.create_block();
        let slow_blk = self.b.create_block();
        self.b.set_cold_block(slow_blk);
        let merge_blk = if !in_tail {
            let blk = self.b.create_block();
            self.b.append_block_param(blk, types::I64);
            Some(blk)
        } else {
            None
        };

        self.b.ins().brif(is_closure, fast_blk, &[], slow_blk, &[]);

        self.b.switch_to_block(fast_blk);
        self.b.seal_block(fast_blk);
        let obj_ptr = self.b.ins().iadd_imm(f_val, -(TAG_CLOSURE as i64));
        let flags = MemFlags::trusted();
        let code_ptr = self.b.ins().load(types::I64, flags, obj_ptr, 0);
        let env_ptr = self.b.ins().iadd_imm(obj_ptr, CLOSURE_HEADER_SIZE as i64);
        if in_tail {
            self.b.ins().return_call_indirect(
                self.closure_sig_ref,
                code_ptr,
                &[self.ctx_val, env_ptr, a_val],
            );
        } else {
            let call = self.b.ins().call_indirect(
                self.closure_sig_ref,
                code_ptr,
                &[self.ctx_val, env_ptr, a_val],
            );
            let res = self.b.inst_results(call)[0];
            self.b.ins().jump(merge_blk.unwrap(), &[BlockArg::Value(res)]);
        }

        self.b.switch_to_block(slow_blk);
        self.b.seal_block(slow_blk);
        let slow_ref = self.rt_ref(RtHelper::ApplySlow, 3, true);
        let call = self.b.ins().call(slow_ref, &[self.ctx_val, f_val, a_val]);
        let slow_res = self.b.inst_results(call)[0];
        if in_tail {
            self.b.ins().return_(&[slow_res]);
            None
        } else {
            let mb = merge_blk.unwrap();
            self.b.ins().jump(mb, &[BlockArg::Value(slow_res)]);
            self.b.switch_to_block(mb);
            self.b.seal_block(mb);
            let res = self.b.block_params(mb)[0];
            self.emit_err_check(res);
            Some(res)
        }
    }

    fn emit_force_val(
        &mut self,
        d_val: cranelift_codegen::ir::Value,
        in_tail: bool,
    ) -> Option<cranelift_codegen::ir::Value> {
        let tag = self.b.ins().band_imm(d_val, TAG_MASK as i64);
        let is_delay = self.b.ins().icmp_imm(IntCC::Equal, tag, TAG_DELAY as i64);

        let fast_blk = self.b.create_block();
        let slow_blk = self.b.create_block();
        self.b.set_cold_block(slow_blk);
        let merge_blk = if !in_tail {
            let blk = self.b.create_block();
            self.b.append_block_param(blk, types::I64);
            Some(blk)
        } else {
            None
        };

        self.b.ins().brif(is_delay, fast_blk, &[], slow_blk, &[]);

        self.b.switch_to_block(fast_blk);
        self.b.seal_block(fast_blk);
        let obj_ptr = self.b.ins().iadd_imm(d_val, -(TAG_DELAY as i64));
        let flags = MemFlags::trusted();
        let code_ptr = self.b.ins().load(types::I64, flags, obj_ptr, 0);
        let env_ptr = self.b.ins().iadd_imm(obj_ptr, DELAY_HEADER_SIZE as i64);
        if in_tail {
            self.b.ins().return_call_indirect(
                self.delay_sig_ref,
                code_ptr,
                &[self.ctx_val, env_ptr],
            );
        } else {
            let call = self.b.ins().call_indirect(
                self.delay_sig_ref,
                code_ptr,
                &[self.ctx_val, env_ptr],
            );
            let res = self.b.inst_results(call)[0];
            self.b.ins().jump(merge_blk.unwrap(), &[BlockArg::Value(res)]);
        }

        self.b.switch_to_block(slow_blk);
        self.b.seal_block(slow_blk);
        let slow_ref = self.rt_ref(RtHelper::ForceSlow, 2, true);
        let call = self.b.ins().call(slow_ref, &[self.ctx_val, d_val]);
        let slow_res = self.b.inst_results(call)[0];
        if in_tail {
            self.b.ins().return_(&[slow_res]);
            None
        } else {
            let mb = merge_blk.unwrap();
            self.b.ins().jump(mb, &[BlockArg::Value(slow_res)]);
            self.b.switch_to_block(mb);
            self.b.seal_block(mb);
            let res = self.b.block_params(mb)[0];
            self.emit_err_check(res);
            Some(res)
        }
    }

    fn emit_saturated_builtin(
        &mut self,
        b_kind: Builtin,
        args: &[cranelift_codegen::ir::Value],
    ) -> cranelift_codegen::ir::Value {
        match b_kind {
            Builtin::AddInteger | Builtin::SubtractInteger | Builtin::MultiplyInteger => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let both_fix = self.b.ins().band_imm(ab_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, both_fix, 0);

                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);

                self.b.ins().brif(is_fix, fast_blk, &[], slow_blk, &[]);

                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let (val, ovf) = match b_kind {
                    Builtin::AddInteger => self.b.ins().sadd_overflow(a, b),
                    Builtin::SubtractInteger => self.b.ins().ssub_overflow(a, b),
                    Builtin::MultiplyInteger => {
                        let a_unshifted = self.b.ins().sshr_imm(a, 1);
                        self.b.ins().smul_overflow(a_unshifted, b)
                    }
                    _ => unreachable!(),
                };
                self.b.ins().brif(ovf, slow_blk, &[], merge_blk, &[BlockArg::Value(val)]);

                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);

                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::QuotientInteger
            | Builtin::RemainderInteger
            | Builtin::DivideInteger
            | Builtin::ModInteger => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let both_fix = self.b.ins().band_imm(ab_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, both_fix, 0);
                // Trunc and floor division/remainder are exact for every
                // nonzero fixnum divisor (matching the boxed path
                // value-for-value). Only division by zero and the
                // MIN_FIXNUM/-1 pair (whose quotient 2^62 is not a fixnum)
                // stay on the slow path; the old `b > 0` restriction sent
                // all negative divisors there.
                let b_nz = self.b.ins().icmp_imm(IntCC::NotEqual, b, 0);
                // Tagged MIN_FIXNUM is i64::MIN; tagged -1 is -2.
                let a_min = self.b.ins().icmp_imm(IntCC::Equal, a, i64::MIN);
                let b_neg1 = self.b.ins().icmp_imm(IntCC::Equal, b, -2);
                let min_edge = self.b.ins().band(a_min, b_neg1);
                let not_edge = self.b.ins().bnot(min_edge);
                let ok0 = self.b.ins().band(is_fix, b_nz);
                let fast_ok = self.b.ins().band(ok0, not_edge);

                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);

                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);

                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let a_raw = self.b.ins().sshr_imm(a, 1);
                let b_raw = self.b.ins().sshr_imm(b, 1);
                // Floor adjustment (Haskell `div`/`mod`): when the trunc
                // remainder is nonzero and the operands disagree in sign,
                // the quotient is one too high and the remainder takes the
                // dividend's sign instead of the divisor's.
                let floor_adj = |builder: &mut FunctionBuilder<'a>, q_or_r: cranelift_codegen::ir::Value| {
                    let r_nz = builder.ins().icmp_imm(IntCC::NotEqual, q_or_r, 0);
                    let xor = builder.ins().bxor(a_raw, b_raw);
                    let neg = builder.ins().icmp_imm(IntCC::SignedLessThan, xor, 0);
                    builder.ins().band(r_nz, neg)
                };
                let raw_res = match b_kind {
                    Builtin::QuotientInteger => self.b.ins().sdiv(a_raw, b_raw),
                    Builtin::RemainderInteger => self.b.ins().srem(a_raw, b_raw),
                    Builtin::DivideInteger => {
                        let q = self.b.ins().sdiv(a_raw, b_raw);
                        let r = self.b.ins().srem(a_raw, b_raw);
                        let adj = floor_adj(&mut self.b, r);
                        let adj64 = self.b.ins().uextend(types::I64, adj);
                        self.b.ins().isub(q, adj64)
                    }
                    _ => {
                        let r = self.b.ins().srem(a_raw, b_raw);
                        let adj = floor_adj(&mut self.b, r);
                        let rb_plus_r = self.b.ins().iadd(r, b_raw);
                        self.b.ins().select(adj, rb_plus_r, r)
                    }
                };
                let encoded = self.b.ins().ishl_imm(raw_res, 1);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(encoded)]);

                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);

                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::EqualsInteger | Builtin::LessThanInteger | Builtin::LessThanEqualsInteger => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let both_fix = self.b.ins().band_imm(ab_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, both_fix, 0);

                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);

                self.b.ins().brif(is_fix, fast_blk, &[], slow_blk, &[]);

                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let cc = match b_kind {
                    Builtin::EqualsInteger => IntCC::Equal,
                    Builtin::LessThanInteger => IntCC::SignedLessThan,
                    Builtin::LessThanEqualsInteger => IntCC::SignedLessThanOrEqual,
                    _ => unreachable!(),
                };
                let cmp = self.b.ins().icmp(cc, a, b);
                let ext = self.b.ins().uextend(types::I64, cmp);
                let scaled = self.b.ins().imul_imm(ext, 8);
                let encoded = self.b.ins().iadd_imm(scaled, VAL_FALSE as i64);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(encoded)]);

                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);

                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::FfiLoad32 => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let both_fix = self.b.ins().band_imm(ab_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, both_fix, 0);
                let ptr_nz = self.b.ins().icmp_imm(IntCC::NotEqual, a, 0);
                let idx_nn = self.b.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, b, 0);
                let ok1 = self.b.ins().band(is_fix, ptr_nz);
                let fast_ok = self.b.ins().band(ok1, idx_nn);

                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);

                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);

                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let raw_ptr = self.b.ins().sshr_imm(a, 1);
                let raw_idx = self.b.ins().sshr_imm(b, 1);
                let byte_off = self.b.ins().ishl_imm(raw_idx, 2);
                let addr = self.b.ins().iadd(raw_ptr, byte_off);
                let val32 = self.b.ins().load(types::I32, MemFlags::new(), addr, 0);
                let val64 = self.b.ins().sextend(types::I64, val32);
                let encoded = self.b.ins().ishl_imm(val64, 1);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(encoded)]);

                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);

                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::FfiStore32 => {
                let a = args[0];
                let b = args[1];
                let c = args[2];
                let ab_or = self.b.ins().bor(a, b);
                let abc_or = self.b.ins().bor(ab_or, c);
                let all_fix = self.b.ins().band_imm(abc_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, all_fix, 0);
                let ptr_nz = self.b.ins().icmp_imm(IntCC::NotEqual, a, 0);
                let idx_nn = self.b.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, b, 0);
                let ok1 = self.b.ins().band(is_fix, ptr_nz);
                let fast_ok = self.b.ins().band(ok1, idx_nn);

                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);

                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);

                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let raw_ptr = self.b.ins().sshr_imm(a, 1);
                let raw_idx = self.b.ins().sshr_imm(b, 1);
                let raw_val = self.b.ins().sshr_imm(c, 1);
                let byte_off = self.b.ins().ishl_imm(raw_idx, 2);
                let addr = self.b.ins().iadd(raw_ptr, byte_off);
                let val32 = self.b.ins().ireduce(types::I32, raw_val);
                self.b.ins().store(MemFlags::new(), val32, addr, 0);
                let unit = self.b.ins().iconst(types::I64, VAL_UNIT as i64);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(unit)]);

                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin3, 5, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b, c]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);

                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::FfiLoadI8 => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let both_fix = self.b.ins().band_imm(ab_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, both_fix, 0);
                let ptr_nz = self.b.ins().icmp_imm(IntCC::NotEqual, a, 0);
                let idx_nn = self.b.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, b, 0);
                let ok1 = self.b.ins().band(is_fix, ptr_nz);
                let fast_ok = self.b.ins().band(ok1, idx_nn);

                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);

                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);

                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let raw_ptr = self.b.ins().sshr_imm(a, 1);
                let raw_idx = self.b.ins().sshr_imm(b, 1);
                let addr = self.b.ins().iadd(raw_ptr, raw_idx);
                let val8 = self.b.ins().load(types::I8, MemFlags::new(), addr, 0);
                let val64 = self.b.ins().sextend(types::I64, val8);
                let encoded = self.b.ins().ishl_imm(val64, 1);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(encoded)]);

                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);

                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::FfiStore8 | Builtin::FfiStore16 | Builtin::FfiStore64 => {
                let a = args[0];
                let b = args[1];
                let c = args[2];
                let ab_or = self.b.ins().bor(a, b);
                let abc_or = self.b.ins().bor(ab_or, c);
                let all_fix = self.b.ins().band_imm(abc_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, all_fix, 0);
                let ptr_nz = self.b.ins().icmp_imm(IntCC::NotEqual, a, 0);
                let idx_nn = self.b.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, b, 0);
                let ok1 = self.b.ins().band(is_fix, ptr_nz);
                let fast_ok = self.b.ins().band(ok1, idx_nn);
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let raw_ptr = self.b.ins().sshr_imm(a, 1);
                let raw_idx = self.b.ins().sshr_imm(b, 1);
                let raw_val = self.b.ins().sshr_imm(c, 1);
                let (byte_off, val_ty) = match b_kind {
                    Builtin::FfiStore8 => (raw_idx, types::I8),
                    Builtin::FfiStore16 => (self.b.ins().ishl_imm(raw_idx, 1), types::I16),
                    _ => (self.b.ins().ishl_imm(raw_idx, 3), types::I64),
                };
                let addr = self.b.ins().iadd(raw_ptr, byte_off);
                if val_ty == types::I64 {
                    self.b.ins().store(MemFlags::new(), raw_val, addr, 0);
                } else {
                    let v = self.b.ins().ireduce(val_ty, raw_val);
                    self.b.ins().store(MemFlags::new(), v, addr, 0);
                }
                let unit = self.b.ins().iconst(types::I64, VAL_UNIT as i64);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(unit)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin3, 5, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b, c]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::FfiLoadU8 | Builtin::FfiLoad16 => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let both_fix = self.b.ins().band_imm(ab_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, both_fix, 0);
                let ptr_nz = self.b.ins().icmp_imm(IntCC::NotEqual, a, 0);
                let idx_nn = self.b.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, b, 0);
                let ok1 = self.b.ins().band(is_fix, ptr_nz);
                let fast_ok = self.b.ins().band(ok1, idx_nn);
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let raw_ptr = self.b.ins().sshr_imm(a, 1);
                let raw_idx = self.b.ins().sshr_imm(b, 1);
                let byte_off = if b_kind == Builtin::FfiLoad16 {
                    self.b.ins().ishl_imm(raw_idx, 1)
                } else {
                    raw_idx
                };
                let addr = self.b.ins().iadd(raw_ptr, byte_off);
                let encoded = if b_kind == Builtin::FfiLoadU8 {
                    let v8 = self.b.ins().load(types::I8, MemFlags::new(), addr, 0);
                    let v64 = self.b.ins().uextend(types::I64, v8);
                    self.b.ins().ishl_imm(v64, 1)
                } else if b_kind == Builtin::FfiLoad16 {
                    let v16 = self.b.ins().load(types::I16, MemFlags::new(), addr, 0);
                    let v64 = self.b.ins().sextend(types::I64, v16);
                    self.b.ins().ishl_imm(v64, 1)
                } else {
                    let v8 = self.b.ins().load(types::I8, MemFlags::new(), addr, 0);
                    let v64 = self.b.ins().sextend(types::I64, v8);
                    self.b.ins().ishl_imm(v64, 1)
                };
                self.b.ins().jump(merge_blk, &[BlockArg::Value(encoded)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::FfiLoad64 => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let both_fix = self.b.ins().band_imm(ab_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, both_fix, 0);
                let ptr_nz = self.b.ins().icmp_imm(IntCC::NotEqual, a, 0);
                let idx_nn = self.b.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, b, 0);
                let ok1 = self.b.ins().band(is_fix, ptr_nz);
                let fast_ok = self.b.ins().band(ok1, idx_nn);
                let fast_blk = self.b.create_block();
                let ok_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let raw_ptr = self.b.ins().sshr_imm(a, 1);
                let raw_idx = self.b.ins().sshr_imm(b, 1);
                let byte_off = self.b.ins().ishl_imm(raw_idx, 3);
                let addr = self.b.ins().iadd(raw_ptr, byte_off);
                let raw = self.b.ins().load(types::I64, MemFlags::new(), addr, 0);
                let shifted = self.b.ins().ishl_imm(raw, 1);
                let back = self.b.ins().sshr_imm(shifted, 1);
                let fits = self.b.ins().icmp(IntCC::Equal, back, raw);
                self.b.ins().brif(fits, ok_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(ok_blk);
                self.b.seal_block(ok_blk);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(shifted)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::F32Add | Builtin::F32Sub | Builtin::F32Mul | Builtin::F32Div | Builtin::F32Lt => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let both_fix = self.b.ins().band_imm(ab_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, both_fix, 0);
                let a_raw = self.b.ins().sshr_imm(a, 1);
                let b_raw = self.b.ins().sshr_imm(b, 1);
                let a_nn = self.b.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, a_raw, 0);
                let b_nn = self.b.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, b_raw, 0);
                let a_lt = self.b.ins().icmp_imm(IntCC::SignedLessThan, a_raw, 4294967296);
                let b_lt = self.b.ins().icmp_imm(IntCC::SignedLessThan, b_raw, 4294967296);
                let ok1 = self.b.ins().band(is_fix, a_nn);
                let ok2 = self.b.ins().band(ok1, b_nn);
                let ok3 = self.b.ins().band(ok2, a_lt);
                let fast_ok = self.b.ins().band(ok3, b_lt);
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let a32 = self.b.ins().ireduce(types::I32, a_raw);
                let b32 = self.b.ins().ireduce(types::I32, b_raw);
                let fa = self.b.ins().bitcast(types::F32, MemFlags::new(), a32);
                let fb = self.b.ins().bitcast(types::F32, MemFlags::new(), b32);
                let encoded = if b_kind == Builtin::F32Lt {
                    let cmp = self.b.ins().fcmp(FloatCC::LessThan, fa, fb);
                    let ext = self.b.ins().uextend(types::I64, cmp);
                    let scaled = self.b.ins().imul_imm(ext, 8);
                    self.b.ins().iadd_imm(scaled, VAL_FALSE as i64)
                } else {
                    let fr = match b_kind {
                        Builtin::F32Add => self.b.ins().fadd(fa, fb),
                        Builtin::F32Sub => self.b.ins().fsub(fa, fb),
                        Builtin::F32Mul => self.b.ins().fmul(fa, fb),
                        _ => self.b.ins().fdiv(fa, fb),
                    };
                    let r32 = self.b.ins().bitcast(types::I32, MemFlags::new(), fr);
                    let r64 = self.b.ins().uextend(types::I64, r32);
                    self.b.ins().ishl_imm(r64, 1)
                };
                self.b.ins().jump(merge_blk, &[BlockArg::Value(encoded)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::F64Add | Builtin::F64Sub | Builtin::F64Mul | Builtin::F64Div => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let both_fix = self.b.ins().band_imm(ab_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, both_fix, 0);
                let fast_blk = self.b.create_block();
                let ok_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(is_fix, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let a_raw = self.b.ins().sshr_imm(a, 1);
                let b_raw = self.b.ins().sshr_imm(b, 1);
                let fa = self.b.ins().bitcast(types::F64, MemFlags::new(), a_raw);
                let fb = self.b.ins().bitcast(types::F64, MemFlags::new(), b_raw);
                let fr = match b_kind {
                    Builtin::F64Add => self.b.ins().fadd(fa, fb),
                    Builtin::F64Sub => self.b.ins().fsub(fa, fb),
                    Builtin::F64Mul => self.b.ins().fmul(fa, fb),
                    _ => self.b.ins().fdiv(fa, fb),
                };
                let raw = self.b.ins().bitcast(types::I64, MemFlags::new(), fr);
                let shifted = self.b.ins().ishl_imm(raw, 1);
                let back = self.b.ins().sshr_imm(shifted, 1);
                let fits = self.b.ins().icmp(IntCC::Equal, back, raw);
                self.b.ins().brif(fits, ok_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(ok_blk);
                self.b.seal_block(ok_blk);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(shifted)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::F64Lt => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let both_fix = self.b.ins().band_imm(ab_or, 1);
                let is_fix = self.b.ins().icmp_imm(IntCC::Equal, both_fix, 0);
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(is_fix, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let a_raw = self.b.ins().sshr_imm(a, 1);
                let b_raw = self.b.ins().sshr_imm(b, 1);
                let fa = self.b.ins().bitcast(types::F64, MemFlags::new(), a_raw);
                let fb = self.b.ins().bitcast(types::F64, MemFlags::new(), b_raw);
                let cmp = self.b.ins().fcmp(FloatCC::LessThan, fa, fb);
                let ext = self.b.ins().uextend(types::I64, cmp);
                let scaled = self.b.ins().imul_imm(ext, 8);
                let encoded = self.b.ins().iadd_imm(scaled, VAL_FALSE as i64);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(encoded)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::IndexByteString | Builtin::IndexArray => {
                // Note: IndexArray has force_count 1; args here are [arr, idx], IndexByteString has [bs, idx].
                let a = args[0];
                let b = args[1];
                let tag_a = self.b.ins().band_imm(a, TAG_MASK as i64);
                let is_heap = self.b.ins().icmp_imm(IntCC::Equal, tag_a, TAG_HEAP as i64);
                let b_bit = self.b.ins().band_imm(b, 1);
                let b_fix = self.b.ins().icmp_imm(IntCC::Equal, b_bit, 0);
                let b_nn = self.b.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, b, 0);
                let ok1 = self.b.ins().band(is_heap, b_fix);
                let pre_ok = self.b.ins().band(ok1, b_nn);

                let hdr_blk = self.b.create_block();
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);

                self.b.ins().brif(pre_ok, hdr_blk, &[], slow_blk, &[]);

                self.b.switch_to_block(hdr_blk);
                self.b.seal_block(hdr_blk);
                let obj_ptr = self.b.ins().iadd_imm(a, -(TAG_HEAP as i64));
                let hdr = self.b.ins().load(types::I64, MemFlags::new(), obj_ptr, 0);
                let expected_hdr = if b_kind == Builtin::IndexByteString {
                    HEAP_BYTESTRING as i64
                } else {
                    HEAP_ARRAY as i64
                };
                let is_kind = self.b.ins().icmp_imm(IntCC::Equal, hdr, expected_hdr);
                let slice_len = self.b.ins().load(types::I64, MemFlags::new(), obj_ptr, SLICE_OFF_LEN);
                let raw_idx = self.b.ins().sshr_imm(b, 1);
                let in_bounds = self.b.ins().icmp(IntCC::UnsignedLessThan, raw_idx, slice_len);
                let fast_ok = self.b.ins().band(is_kind, in_bounds);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);

                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let data_ptr = self.b.ins().load(types::I64, MemFlags::new(), obj_ptr, SLICE_OFF_DATA_PTR);
                let res_val = if b_kind == Builtin::IndexByteString {
                    let elem_ptr = self.b.ins().iadd(data_ptr, raw_idx);
                    let byte8 = self.b.ins().load(types::I8, MemFlags::new(), elem_ptr, 0);
                    let byte64 = self.b.ins().uextend(types::I64, byte8);
                    self.b.ins().ishl_imm(byte64, 1)
                } else {
                    let byte_off = self.b.ins().ishl_imm(raw_idx, 3);
                    let elem_ptr = self.b.ins().iadd(data_ptr, byte_off);
                    self.b.ins().load(types::I64, MemFlags::new(), elem_ptr, 0)
                };
                self.b.ins().jump(merge_blk, &[BlockArg::Value(res_val)]);

                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);

                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::I32Add
            | Builtin::I32Sub
            | Builtin::I32Mul
            | Builtin::I32And
            | Builtin::I32Or
            | Builtin::I32Xor
            | Builtin::I32Shl
            | Builtin::I32ShrU
            | Builtin::I32Sar => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let is_fix = { let m = self.b.ins().band_imm(ab_or, 1); self.b.ins().icmp_imm(IntCC::Equal, m, 0) };
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(is_fix, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let a32 = { let r = self.b.ins().sshr_imm(a, 1); self.b.ins().ireduce(types::I32, r) };
                let b32 = { let r = self.b.ins().sshr_imm(b, 1); self.b.ins().ireduce(types::I32, r) };
                let r32 = match b_kind {
                    Builtin::I32Add => self.b.ins().iadd(a32, b32),
                    Builtin::I32Sub => self.b.ins().isub(a32, b32),
                    Builtin::I32Mul => self.b.ins().imul(a32, b32),
                    Builtin::I32And => self.b.ins().band(a32, b32),
                    Builtin::I32Or => self.b.ins().bor(a32, b32),
                    Builtin::I32Xor => self.b.ins().bxor(a32, b32),
                    Builtin::I32Shl => {
                        let sh = self.b.ins().band_imm(b32, 31);
                        self.b.ins().ishl(a32, sh)
                    }
                    Builtin::I32ShrU => {
                        let sh = self.b.ins().band_imm(b32, 31);
                        self.b.ins().ushr(a32, sh)
                    }
                    _ => {
                        let sh = self.b.ins().band_imm(b32, 31);
                        self.b.ins().sshr(a32, sh)
                    }
                };
                let encoded = { let e = self.b.ins().sextend(types::I64, r32); self.b.ins().ishl_imm(e, 1) };
                self.b.ins().jump(merge_blk, &[BlockArg::Value(encoded)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::I32DivS | Builtin::I32DivU | Builtin::I32RemS | Builtin::I32RemU => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let is_fix = { let m = self.b.ins().band_imm(ab_or, 1); self.b.ins().icmp_imm(IntCC::Equal, m, 0) };
                let a32 = { let r = self.b.ins().sshr_imm(a, 1); self.b.ins().ireduce(types::I32, r) };
                let b32 = { let r = self.b.ins().sshr_imm(b, 1); self.b.ins().ireduce(types::I32, r) };
                let b_nz = self.b.ins().icmp_imm(IntCC::NotEqual, b32, 0);
                let ok0 = self.b.ins().band(is_fix, b_nz);
                // Exclude MIN/-1 from fast path (slow path traps DivS, yields 0 RemS);
                // hardware div would fault on that input.
                let fast_ok = if b_kind == Builtin::I32DivS || b_kind == Builtin::I32RemS {
                    let is_min = self.b.ins().icmp_imm(IntCC::Equal, a32, i32::MIN as i64);
                    let is_m1 = self.b.ins().icmp_imm(IntCC::Equal, b32, -1);
                    let bad = self.b.ins().band(is_min, is_m1);
                    let not_bad = self.b.ins().bnot(bad);
                    self.b.ins().band(ok0, not_bad)
                } else {
                    ok0
                };
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let r32 = match b_kind {
                    Builtin::I32DivS => self.b.ins().sdiv(a32, b32),
                    Builtin::I32DivU => self.b.ins().udiv(a32, b32),
                    Builtin::I32RemS => self.b.ins().srem(a32, b32),
                    _ => self.b.ins().urem(a32, b32),
                };
                let encoded = { let e = self.b.ins().sextend(types::I64, r32); self.b.ins().ishl_imm(e, 1) };
                self.b.ins().jump(merge_blk, &[BlockArg::Value(encoded)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::FixedMul16 => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let is_fix = { let m = self.b.ins().band_imm(ab_or, 1); self.b.ins().icmp_imm(IntCC::Equal, m, 0) };
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(is_fix, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let a32 = { let r = self.b.ins().sshr_imm(a, 1); self.b.ins().ireduce(types::I32, r) };
                let b32 = { let r = self.b.ins().sshr_imm(b, 1); self.b.ins().ireduce(types::I32, r) };
                let a64 = self.b.ins().sextend(types::I64, a32);
                let b64 = self.b.ins().sextend(types::I64, b32);
                let prod = self.b.ins().imul(a64, b64);
                let shifted = self.b.ins().sshr_imm(prod, 16);
                let r32 = self.b.ins().ireduce(types::I32, shifted);
                let encoded = { let e = self.b.ins().sextend(types::I64, r32); self.b.ins().ishl_imm(e, 1) };
                self.b.ins().jump(merge_blk, &[BlockArg::Value(encoded)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::FixedDiv16 => {
                let a = args[0];
                let b = args[1];
                let ab_or = self.b.ins().bor(a, b);
                let is_fix = { let m = self.b.ins().band_imm(ab_or, 1); self.b.ins().icmp_imm(IntCC::Equal, m, 0) };
                let fast_blk = self.b.create_block();
                let sat_blk = self.b.create_block();
                let norm_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(is_fix, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let a32 = { let r = self.b.ins().sshr_imm(a, 1); self.b.ins().ireduce(types::I32, r) };
                let b32 = { let r = self.b.ins().sshr_imm(b, 1); self.b.ins().ireduce(types::I32, r) };
                let a64 = self.b.ins().sextend(types::I64, a32);
                let b64 = self.b.ins().sextend(types::I64, b32);
                let a_neg = self.b.ins().icmp_imm(IntCC::SignedLessThan, a64, 0);
                let a_abs = { let n = self.b.ins().ineg(a64); self.b.ins().select(a_neg, n, a64) };
                let b_neg = self.b.ins().icmp_imm(IntCC::SignedLessThan, b64, 0);
                let b_abs = { let n = self.b.ins().ineg(b64); self.b.ins().select(b_neg, n, b64) };
                let lhs = self.b.ins().ushr_imm(a_abs, 14);
                let cond_sat = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, lhs, b_abs);
                self.b.ins().brif(cond_sat, sat_blk, &[], norm_blk, &[]);
                self.b.switch_to_block(sat_blk);
                self.b.seal_block(sat_blk);
                let xor64 = { let x = self.b.ins().bxor(a32, b32); self.b.ins().sextend(types::I64, x) };
                let sign_neg = self.b.ins().icmp_imm(IntCC::SignedLessThan, xor64, 0);
                let sat_min = self.b.ins().iconst(types::I64, i32::MIN as i64);
                let sat_max = self.b.ins().iconst(types::I64, i32::MAX as i64);
                let sat_val = self.b.ins().select(sign_neg, sat_min, sat_max);
                let sat_enc = self.b.ins().ishl_imm(sat_val, 1);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(sat_enc)]);
                self.b.switch_to_block(norm_blk);
                self.b.seal_block(norm_blk);
                let shifted = self.b.ins().ishl_imm(a64, 16);
                let q = self.b.ins().sdiv(shifted, b64);
                let r32 = self.b.ins().ireduce(types::I32, q);
                let norm_enc = { let e = self.b.ins().sextend(types::I64, r32); self.b.ins().ishl_imm(e, 1) };
                self.b.ins().jump(merge_blk, &[BlockArg::Value(norm_enc)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::MemLoadI8
            | Builtin::MemLoadU8
            | Builtin::MemLoadI16
            | Builtin::MemLoadU16
            | Builtin::MemLoadI32
            | Builtin::MemLoadU32
            | Builtin::MemLoadI64 => {
                let a = args[0];
                let width: i64 = match b_kind {
                    Builtin::MemLoadI8 | Builtin::MemLoadU8 => 1,
                    Builtin::MemLoadI16 | Builtin::MemLoadU16 => 2,
                    Builtin::MemLoadI32 | Builtin::MemLoadU32 => 4,
                    _ => 8,
                };
                // Hoisted base/len plus a single unsigned compare against the
                // saturating limit (exact for every mem_len and raw).
                let raw = self.b.ins().sshr_imm(a, 1);
                let limit = self.mem_limit_for(width);
                let in_bounds = self
                    .b
                    .ins()
                    .icmp(IntCC::UnsignedLessThan, raw, limit);
                let is_fix = { let m = self.b.ins().band_imm(a, 1); self.b.ins().icmp_imm(IntCC::Equal, m, 0) };
                let fast_ok = self.b.ins().band(is_fix, in_bounds);
                let fast_blk = self.b.create_block();
                let ok_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let base = self.mem_base;
                let addr = self.b.ins().iadd(base, raw);
                let flags = MemFlags::new();
                let encoded = match b_kind {
                    Builtin::MemLoadI8 => {
                        let v = self.b.ins().load(types::I8, flags, addr, 0);
                        { let e = self.b.ins().sextend(types::I64, v); self.b.ins().ishl_imm(e, 1) }
                    }
                    Builtin::MemLoadU8 => {
                        let v = self.b.ins().load(types::I8, flags, addr, 0);
                        { let e = self.b.ins().uextend(types::I64, v); self.b.ins().ishl_imm(e, 1) }
                    }
                    Builtin::MemLoadI16 => {
                        let v = self.b.ins().load(types::I16, flags, addr, 0);
                        { let e = self.b.ins().sextend(types::I64, v); self.b.ins().ishl_imm(e, 1) }
                    }
                    Builtin::MemLoadU16 => {
                        let v = self.b.ins().load(types::I16, flags, addr, 0);
                        { let e = self.b.ins().uextend(types::I64, v); self.b.ins().ishl_imm(e, 1) }
                    }
                    Builtin::MemLoadI32 => {
                        let v = self.b.ins().load(types::I32, flags, addr, 0);
                        { let e = self.b.ins().sextend(types::I64, v); self.b.ins().ishl_imm(e, 1) }
                    }
                    Builtin::MemLoadU32 => {
                        let v = self.b.ins().load(types::I32, flags, addr, 0);
                        { let e = self.b.ins().uextend(types::I64, v); self.b.ins().ishl_imm(e, 1) }
                    }
                    _ => {
                        let v = self.b.ins().load(types::I64, flags, addr, 0);
                        let shifted = self.b.ins().ishl_imm(v, 1);
                        let back = self.b.ins().sshr_imm(shifted, 1);
                        let fits = self.b.ins().icmp(IntCC::Equal, back, v);
                        self.b.ins().brif(fits, ok_blk, &[], slow_blk, &[]);
                        self.b.switch_to_block(ok_blk);
                        self.b.seal_block(ok_blk);
                        self.b.ins().jump(merge_blk, &[BlockArg::Value(shifted)]);
                        // Fall through value unused on the fits path; slow path
                        // below overwrites merge via its own jump. Emit shifted.
                        shifted
                    }
                };
                if b_kind == Builtin::MemLoadI64 {
                    // ok_blk already jumped to merge; slow_blk still needs sealing
                    // and its jump. The fast_blk fallthrough terminator was the
                    // brif above, so switch to slow here.
                    self.b.switch_to_block(slow_blk);
                    self.b.seal_block(slow_blk);
                    let fref = self.rt_ref(RtHelper::Builtin1, 3, true);
                    let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                    let call = self.b.ins().call(fref, &[self.ctx_val, bid, a]);
                    let slow_res = self.b.inst_results(call)[0];
                    self.emit_err_check(slow_res);
                    self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                } else {
                    let _ = encoded;
                    self.b.seal_block(ok_blk);
                    self.b.ins().jump(merge_blk, &[BlockArg::Value(encoded)]);
                    self.b.switch_to_block(slow_blk);
                    self.b.seal_block(slow_blk);
                    let fref = self.rt_ref(RtHelper::Builtin1, 3, true);
                    let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                    let call = self.b.ins().call(fref, &[self.ctx_val, bid, a]);
                    let slow_res = self.b.inst_results(call)[0];
                    self.emit_err_check(slow_res);
                    self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                }
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::MemStore8 | Builtin::MemStore16 | Builtin::MemStore32 | Builtin::MemStore64 => {
                let a = args[0];
                let b = args[1];
                let width: i64 = match b_kind {
                    Builtin::MemStore8 => 1,
                    Builtin::MemStore16 => 2,
                    Builtin::MemStore32 => 4,
                    _ => 8,
                };
                // Hoisted base/len plus a single unsigned compare against the
                // saturating limit (exact for every mem_len and raw).
                let or_ab = self.b.ins().bor(a, b);
                let is_fix = { let m = self.b.ins().band_imm(or_ab, 1); self.b.ins().icmp_imm(IntCC::Equal, m, 0) };
                let raw = self.b.ins().sshr_imm(a, 1);
                let limit = self.mem_limit_for(width);
                let in_bounds = self
                    .b
                    .ins()
                    .icmp(IntCC::UnsignedLessThan, raw, limit);
                let fast_ok = self.b.ins().band(is_fix, in_bounds);
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let base = self.mem_base;
                let addr = self.b.ins().iadd(base, raw);
                let raw_val = self.b.ins().sshr_imm(b, 1);
                let flags = MemFlags::new();
                match b_kind {
                    Builtin::MemStore8 => {
                        let v = self.b.ins().ireduce(types::I8, raw_val);
                        self.b.ins().store(flags, v, addr, 0);
                    }
                    Builtin::MemStore16 => {
                        let v = self.b.ins().ireduce(types::I16, raw_val);
                        self.b.ins().store(flags, v, addr, 0);
                    }
                    Builtin::MemStore32 => {
                        let v = self.b.ins().ireduce(types::I32, raw_val);
                        self.b.ins().store(flags, v, addr, 0);
                    }
                    _ => {
                        self.b.ins().store(flags, raw_val, addr, 0);
                    }
                }
                let unit = self.b.ins().iconst(types::I64, VAL_UNIT as i64);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(unit)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b]);
                let slow_res = self.b.inst_results(call)[0];
                self.emit_err_check(slow_res);
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                self.b.block_params(merge_blk)[0]
            }
            Builtin::MemSet | Builtin::MemCopy | Builtin::MemMove => {
                let (a, b, c) = (args[0], args[1], args[2]);
                // All-fixnum operands skip the generic dispatch: one inline
                // tag check, then a direct C-ABI helper that validates
                // ranges and runs the single memory operation. Anything else
                // (or any failure inside the helper) takes the exact boxed
                // path, so traps and errors match bit-for-bit.
                let ab_or = self.b.ins().bor(a, b);
                let abc_or = self.b.ins().bor(ab_or, c);
                let all_fix = self.b.ins().band_imm(abc_or, 1);
                let fast_ok = self.b.ins().icmp_imm(IntCC::Equal, all_fix, 0);
                let fast_blk = self.b.create_block();
                let slow_blk = self.b.create_block();
                self.b.set_cold_block(slow_blk);
                let merge_blk = self.b.create_block();
                self.b.append_block_param(merge_blk, types::I64);
                self.b.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                self.b.switch_to_block(fast_blk);
                self.b.seal_block(fast_blk);
                let helper = match b_kind {
                    Builtin::MemSet => RtHelper::MemSetFast,
                    Builtin::MemCopy => RtHelper::MemCopyFast,
                    _ => RtHelper::MemMoveFast,
                };
                let fref = self.rt_ref(helper, 4, true);
                let call = self.b.ins().call(fref, &[self.ctx_val, a, b, c]);
                let fast_res = self.b.inst_results(call)[0];
                self.b.ins().jump(merge_blk, &[BlockArg::Value(fast_res)]);
                self.b.switch_to_block(slow_blk);
                self.b.seal_block(slow_blk);
                let fref = self.rt_ref(RtHelper::Builtin3, 5, true);
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let call = self.b.ins().call(fref, &[self.ctx_val, bid, a, b, c]);
                let slow_res = self.b.inst_results(call)[0];
                self.b.ins().jump(merge_blk, &[BlockArg::Value(slow_res)]);
                self.b.switch_to_block(merge_blk);
                self.b.seal_block(merge_blk);
                let res = self.b.block_params(merge_blk)[0];
                self.emit_err_check(res);
                res
            }
            _ => {
                let bid = self.b.ins().iconst(types::I64, b_kind.builtin_id() as i64);
                let res = match args.len() {
                    1 => {
                        let fref = self.rt_ref(RtHelper::Builtin1, 3, true);
                        let call = self.b.ins().call(fref, &[self.ctx_val, bid, args[0]]);
                        self.b.inst_results(call)[0]
                    }
                    2 => {
                        let fref = self.rt_ref(RtHelper::Builtin2, 4, true);
                        let call = self.b.ins().call(fref, &[self.ctx_val, bid, args[0], args[1]]);
                        self.b.inst_results(call)[0]
                    }
                    3 => {
                        let fref = self.rt_ref(RtHelper::Builtin3, 5, true);
                        let call = self.b.ins().call(fref, &[self.ctx_val, bid, args[0], args[1], args[2]]);
                        self.b.inst_results(call)[0]
                    }
                    4 => {
                        let fref = self.rt_ref(RtHelper::Builtin4, 6, true);
                        let call = self.b.ins().call(
                            fref,
                            &[self.ctx_val, bid, args[0], args[1], args[2], args[3]],
                        );
                        self.b.inst_results(call)[0]
                    }
                    6 => {
                        let fref = self.rt_ref(RtHelper::Builtin6, 8, true);
                        let call = self.b.ins().call(
                            fref,
                            &[
                                self.ctx_val,
                                bid,
                                args[0],
                                args[1],
                                args[2],
                                args[3],
                                args[4],
                                args[5],
                            ],
                        );
                        self.b.inst_results(call)[0]
                    }
                    n => unreachable!("unexpected builtin arity {n}"),
                };
                self.emit_err_check(res);
                res
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OutputValue;
    use crate::flat_ast::FlatAst;
    use crate::ir::lower_program;
    use crate::parser::parse_program;

    fn budgeted_agreement(src: &str, expected: OutputValue) {
        let prog = parse_program(src).unwrap_or_else(|e| panic!("parse {src}: {e}"));
        let cfg = JitConfig {
            track_budget: true,
            capture_clif: false,
            opt_level: OptLevel::Speed,
        };
        let jit = JitEngine::new().expect("jit engine");
        let (base_val, base_spent) = {
            let r = jit
                .compile_baseline(FlatAst::from_program(&prog), cfg)
                .expect("baseline compile")
                .execute(ExBudget::unlimited());
            (
                r.value.unwrap_or_else(|e| panic!("baseline eval {src}: {e}")),
                r.budget_spent,
            )
        };
        let ir = lower_program(&prog).expect("lower");
        for lazy in [false, true] {
            let (t2_val, t2_spent) = if lazy {
                let r = jit
                    .compile_lazy(ir.clone(), cfg)
                    .expect("lazy compile")
                    .execute(ExBudget::unlimited());
                (
                    r.value.unwrap_or_else(|e| panic!("lazy eval {src}: {e}")),
                    r.budget_spent,
                )
            } else {
                let r = jit
                    .compile(&ir, cfg)
                    .expect("tier2 compile")
                    .execute(ExBudget::unlimited());
                (
                    r.value.unwrap_or_else(|e| panic!("tier2 eval {src}: {e}")),
                    r.budget_spent,
                )
            };
            let tag = if lazy { "lazy" } else { "tier2" };
            assert_eq!(t2_val, expected, "{tag} value for {src}");
            assert_eq!(t2_spent, base_spent, "{tag} budget parity for {src}");
        }
        assert_eq!(base_val, expected, "baseline value for {src}");
    }

    fn int_out(v: i128) -> OutputValue {
        OutputValue::Constant(Constant::Integer(num_bigint::BigInt::from(v)))
    }

    /// Single tail `Force` of a `Let`-bound delay: value and exact budget
    /// must match the heap path bit-for-bit.
    #[test]
    fn delay_join_single_tail_force_parity() {
        budgeted_agreement(
            "(program 1.1.0 [[(lam a (lam b (force a))) (delay (con integer 7))] (delay (con integer 9))])",
            int_out(7),
        );
    }

    /// One continuation forced at the end of both `if` branches shares a
    /// single join block (the `uplcc` `ifcont` pattern). The source uses
    /// the forced-`ifThenElse`-over-delays shape so the lowerer fuses it
    /// to a real `IfThenElse` with tail forces.
    #[test]
    fn delay_join_shared_branch_forces_parity() {
        for cond in ["(con bool True)", "(con bool False)"] {
            let src = format!(
                "(program 1.1.0 [[(lam a (lam b (force [[[(force (builtin ifThenElse)) {cond}] (delay (force a))] (delay (force a))]))) (delay (con integer 7))] (delay (con integer 9))])"
            );
            budgeted_agreement(&src, int_out(7));
        }
    }

    /// A dominating `MemLoadI32(x)` before `Let d = MakeDelay(..)` proves
    /// `x` for the shared join-block body `MemLoadI32(x + 4)`, reached by
    /// tail `Force(d)` from both `if` branches: exact value + budgeted
    /// parity for a valid address, an out-of-bounds second load only, and
    /// a trapping BigInt first address.
    #[test]
    fn delay_join_preserves_pre_body_flow_parity() {
        let store = "[[(builtin memStore32) (con integer 516)] (con integer 222)]";
        let delay_body =
            "[(builtin memLoadI32) [[(builtin addInteger) x] (con integer 4)]]";
        let force_if = "(force [[[(force (builtin ifThenElse)) c] \
            (delay (force d))] (delay (force d))])";
        let make_src = |x_val: &str, cond: &str| {
            let body = format!(
                "[(lam _ [(lam c [(lam d {force_if}) (delay {delay_body})]) \
                 (con bool {cond})]) [(builtin memLoadI32) x]]"
            );
            let full = format!("[(lam x {body}) (con integer {x_val})]");
            format!("(program 1.1.0 [(lam _ {full}) {store}])")
        };
        // Valid: x = 512 loads, then the join body loads x + 4 == 222 from
        // either branch.
        for cond in ["True", "False"] {
            budgeted_agreement(&make_src("512", cond), int_out(222));
        }
        // OOB on the second load only: x = 33554428 is the last valid
        // `MemLoadI32` address; x + 4 == 33554432 is one past the 32 MiB
        // memory and traps inside the join body.
        for cond in ["True", "False"] {
            trap_parity(&make_src("33554428", cond));
        }
        // BigInt address: the dominating first load already traps.
        trap_parity(&make_src("1180591620717411303424", "True"));
    }

    /// A delay used as a function (non-tail `Force`) escapes and keeps the
    /// heap object: same value and budget as the reference engine.
    #[test]
    fn delay_escape_to_apply_parity() {
        budgeted_agreement(
            "(program 1.1.0 [[(lam a (lam b [(force a) (con integer 1)])) (delay (lam x x))] (delay (con integer 9))])",
            int_out(1),
        );
    }

    /// `I32Add(x, 0)` identity plus proven `MemLoadI32`: last-byte store /
    /// load round-trips through the branchless fast path.
    #[test]
    fn mem_last_byte_and_i32add_identity_parity() {
        // mem[64] = 0x12345678; i32Add(load32(64), 0) == 0x12345678.
        let store = "[(builtin memStore32) (con integer 64) (con integer 305419896)]";
        let load = "[(builtin i32Add) [(builtin memLoadI32) (con integer 64)] (con integer 0)]";
        let src = format!("(program 1.1.0 [(lam _ {load}) {store}])");
        budgeted_agreement(&src, int_out(0x12345678));
    }

    /// Out-of-bounds by one byte traps identically on the proven path.
    #[test]
    fn mem_oob_by_one_traps_parity() {
        let prog = parse_program(
            "(program 1.1.0 [(builtin memLoadU8) (con integer 33554432)])",
        )
        .expect("parse");
        let cfg = JitConfig {
            track_budget: true,
            capture_clif: false,
            opt_level: OptLevel::Speed,
        };
        let jit = JitEngine::new().expect("jit engine");
        // Default 32 MiB linear memory: last valid byte is 33554431.
        let base_trapped = jit
            .compile_baseline(FlatAst::from_program(&prog), cfg)
            .expect("baseline compile")
            .execute(ExBudget::unlimited())
            .value
            .is_err();
        let ir = lower_program(&prog).expect("lower");
        let t2_trapped = jit
            .compile(&ir, cfg)
            .expect("tier2 compile")
            .execute(ExBudget::unlimited())
            .value
            .is_err();
        assert!(base_trapped, "baseline must trap OOB+1");
        assert!(t2_trapped, "tier2 must trap OOB+1");
    }

    /// `EqualsInteger(IfThenElse(c, 1, 0), 0)` fuses to `!c` with exact
    /// budget parity. The inner `if` needs a proven comparison condition
    /// (so the fused predicate exists) and delay branches (so the lowerer
    /// builds a real `IfThenElse`).
    #[test]
    fn if01_equals_fusion_parity() {
        for (cmp, expected) in [
            ("[[(builtin equalsInteger) (con integer 3)] (con integer 3)]", 20),
            ("[[(builtin equalsInteger) (con integer 3)] (con integer 4)]", 10),
        ] {
            let fused = format!(
                "(force [[[(force (builtin ifThenElse)) {cmp}] (delay (con integer 1))] (delay (con integer 0))])"
            );
            let inner =
                format!("[[(builtin equalsInteger) {fused}] (con integer 0)]");
            let src = format!(
                "(program 1.1.0 (force [[[(force (builtin ifThenElse)) {inner}] (delay (con integer 10))] (delay (con integer 20))]))"
            );
            budgeted_agreement(&src, int_out(expected));
        }
    }

    /// `EqualsInteger(IfThenElse(c, 1, 0), k)` fusion with ASYMMETRIC
    /// wrapper steps around the inner branches (`force (delay ...)`
    /// cancellation on one side only): only the taken branch's wrappers
    /// may be charged, so both outcomes must match the baseline
    /// bit-for-bit.
    #[test]
    fn if01_asymmetric_fusion_parity() {
        for (cmp, expected) in [
            ("[[(builtin equalsInteger) (con integer 3)] (con integer 3)]", 20),
            ("[[(builtin equalsInteger) (con integer 3)] (con integer 4)]", 10),
        ] {
            let fused = format!(
                "(force [[[(force (builtin ifThenElse)) {cmp}] (delay (force (delay (con integer 1))))] (delay (con integer 0))])"
            );
            let inner =
                format!("[[(builtin equalsInteger) {fused}] (con integer 0)]");
            let src = format!(
                "(program 1.1.0 (force [[[(force (builtin ifThenElse)) {inner}] (delay (con integer 10))] (delay (con integer 20))]))"
            );
            budgeted_agreement(&src, int_out(expected));
        }
    }

    /// Budgeted *and* unbudgeted agreement between the reference engine and
    /// both Tier-2 paths (lazy + eager).
    fn full_agreement(src: &str, expected: OutputValue) {
        budgeted_agreement(src, expected.clone());
        let prog = parse_program(src).unwrap_or_else(|e| panic!("parse {src}: {e}"));
        for track in [false] {
            let cfg = JitConfig {
                track_budget: track,
                capture_clif: false,
                opt_level: OptLevel::Speed,
            };
            let jit = JitEngine::new().expect("jit engine");
            let base_val = jit
                .compile_baseline(FlatAst::from_program(&prog), cfg)
                .expect("baseline compile")
                .execute(ExBudget::unlimited())
                .value
                .unwrap_or_else(|e| panic!("baseline eval {src}: {e}"));
            assert_eq!(base_val, expected, "unbudgeted baseline value for {src}");
            let ir = lower_program(&prog).expect("lower");
            for lazy in [false, true] {
                let t2_val = if lazy {
                    jit.compile_lazy(ir.clone(), cfg)
                        .expect("lazy compile")
                        .execute(ExBudget::unlimited())
                        .value
                        .unwrap_or_else(|e| panic!("lazy eval {src}: {e}"))
                } else {
                    jit.compile(&ir, cfg)
                        .expect("tier2 compile")
                        .execute(ExBudget::unlimited())
                        .value
                        .unwrap_or_else(|e| panic!("tier2 eval {src}: {e}"))
                };
                let tag = if lazy { "lazy" } else { "tier2" };
                assert_eq!(t2_val, expected, "{tag} unbudgeted value for {src}");
            }
        }
    }

    /// `DivideInteger` / `ModInteger` floor semantics on the inline fixnum
    /// fast path: all four sign combinations plus exact multiples.
    #[test]
    fn divide_mod_floor_sign_parity() {
        // (builtin, a, b, expected)
        for (op, a, b, expected) in [
            ("divideInteger", 7, 3, 2),
            ("divideInteger", -7, 3, -3),
            ("divideInteger", 7, -3, -3),
            ("divideInteger", -7, -3, 2),
            ("divideInteger", 9, 3, 3),
            ("divideInteger", -9, 3, -3),
            ("divideInteger", 0, 5, 0),
            ("divideInteger", 0, -5, 0),
            ("modInteger", 7, 3, 1),
            ("modInteger", -7, 3, 2),
            ("modInteger", 7, -3, -2),
            ("modInteger", -7, -3, -1),
            ("modInteger", 9, 3, 0),
            ("modInteger", -9, -3, 0),
            ("quotientInteger", 7, 3, 2),
            ("quotientInteger", -7, 3, -2),
            ("quotientInteger", 7, -3, -2),
            ("quotientInteger", -7, -3, 2),
            ("remainderInteger", 7, 3, 1),
            ("remainderInteger", -7, 3, -1),
            ("remainderInteger", 7, -3, 1),
            ("remainderInteger", -7, -3, -1),
        ] {
            let src = format!(
                "(program 1.1.0 [[(builtin {op}) (con integer {a})] (con integer {b})])"
            );
            full_agreement(&src, int_out(expected));
        }
    }

    /// `MIN_FIXNUM / -1` overflows fixnums (slow BigInt path): the quotient
    /// is exactly `2^62`. Division by zero traps identically everywhere.
    #[test]
    fn divide_edge_parity() {
        let min = -(1i128 << 62);
        let src = format!(
            "(program 1.1.0 [[(builtin divideInteger) (con integer {min})] (con integer -1)])"
        );
        full_agreement(&src, int_out(1i128 << 62));
        let src = format!(
            "(program 1.1.0 [[(builtin quotientInteger) (con integer {min})] (con integer -1)])"
        );
        full_agreement(&src, int_out(1i128 << 62));
        for op in ["divideInteger", "modInteger", "quotientInteger", "remainderInteger"] {
            let prog = parse_program(&format!(
                "(program 1.1.0 [[(builtin {op}) (con integer 7)] (con integer 0)])"
            ))
            .expect("parse");
            let cfg = JitConfig {
                track_budget: true,
                capture_clif: false,
                opt_level: OptLevel::Speed,
            };
            let jit = JitEngine::new().expect("jit engine");
            let base_trapped = jit
                .compile_baseline(FlatAst::from_program(&prog), cfg)
                .expect("baseline compile")
                .execute(ExBudget::unlimited())
                .value
                .is_err();
            assert!(base_trapped, "baseline must trap {op} by zero");
            let ir = lower_program(&prog).expect("lower");
            for lazy in [false, true] {
                let t2_trapped = if lazy {
                    jit.compile_lazy(ir.clone(), cfg)
                        .expect("lazy compile")
                        .execute(ExBudget::unlimited())
                        .value
                        .is_err()
                } else {
                    jit.compile(&ir, cfg)
                        .expect("tier2 compile")
                        .execute(ExBudget::unlimited())
                        .value
                        .is_err()
                };
                assert!(t2_trapped, "tier2 must trap {op} by zero (lazy={lazy})");
            }
        }
    }

    /// `MemSet` / `MemCopy` / `MemMove` fast helpers: round-trips, overlap,
    /// out-of-bounds traps, and BigInt-operand slow-path parity.
    #[test]
    fn mem_set_copy_move_parity() {
        // memSet(100, 0xAB, 4) then load back each byte; sum == 4 * 0xAB.
        let set = "[[[(builtin memSet) (con integer 100)] (con integer 171)] (con integer 4)]";
        let mut sum = "(con integer 0)".to_string();
        for i in 0..4 {
            sum = format!(
                "[[(builtin addInteger) [(builtin memLoadU8) (con integer {})]] {sum}]",
                100 + i
            );
        }
        full_agreement(
            &format!("(program 1.1.0 [(lam _ {sum}) {set}])"),
            int_out(4 * 171),
        );
        // Overlapping memMove: bytes 200..203 = 10,20,30,40 then move
        // 200->202 (len 4). Result at 202..206 is 10,20,30,40 (memmove
        // semantics): single-expression chain via nested lams.
        let src = "(program 1.1.0 [(lam _ [(lam _ [(lam _ [(lam _ [(lam _ S4) M]) S3]) S2]) S1]) S0])"
            .replace("S0", "[[(builtin memStore8) (con integer 200)] (con integer 10)]")
            .replace("S1", "[[(builtin memStore8) (con integer 201)] (con integer 20)]")
            .replace("S2", "[[(builtin memStore8) (con integer 202)] (con integer 30)]")
            .replace("S3", "[[(builtin memStore8) (con integer 203)] (con integer 40)]")
            .replace(
                "M",
                "[[[(builtin memMove) (con integer 202)] (con integer 200)] (con integer 4)]",
            )
            .replace(
                "S4",
                "[[(builtin addInteger) [(builtin memLoadU8) (con integer 202)]] [[(builtin addInteger) [(builtin memLoadU8) (con integer 203)]] [[(builtin addInteger) [(builtin memLoadU8) (con integer 204)]] [(builtin memLoadU8) (con integer 205)]]]]",
            );
        full_agreement(&src, int_out(10 + 20 + 30 + 40));
        // memCopy happy path.
        let src = "(program 1.1.0 [(lam _ [(lam _ [(builtin memLoadU8) (con integer 302)]) C]) S])"
            .replace(
                "S",
                "[[(builtin memStore8) (con integer 300)] (con integer 77)]",
            )
            .replace(
                "C",
                "[[[(builtin memCopy) (con integer 302)] (con integer 300)] (con integer 1)]",
            );
        full_agreement(&src, int_out(77));
        // Out-of-bounds traps identically (set past the end, copy past end,
        // negative address, huge BigInt operand on the slow path).
        for src in [
            "(program 1.1.0 [[[(builtin memSet) (con integer 33554432)] (con integer 1)] (con integer 1)])",
            "(program 1.1.0 [[[(builtin memCopy) (con integer 33554431)] (con integer 0)] (con integer 2)])",
            "(program 1.1.0 [[[(builtin memMove) (con integer 0)] (con integer -1)] (con integer 1)])",
            "(program 1.1.0 [[[(builtin memSet) (con integer 0)] (con integer 1180591620717411303424)] (con integer 1)])",
        ] {
            let prog = parse_program(src).expect("parse");
            let cfg = JitConfig {
                track_budget: true,
                capture_clif: false,
                opt_level: OptLevel::Speed,
            };
            let jit = JitEngine::new().expect("jit engine");
            let base_trapped = jit
                .compile_baseline(FlatAst::from_program(&prog), cfg)
                .expect("baseline compile")
                .execute(ExBudget::unlimited())
                .value
                .is_err();
            assert!(base_trapped, "baseline must trap: {src}");
            let ir = lower_program(&prog).expect("lower");
            for lazy in [false, true] {
                let t2_trapped = if lazy {
                    jit.compile_lazy(ir.clone(), cfg)
                        .expect("lazy compile")
                        .execute(ExBudget::unlimited())
                        .value
                        .is_err()
                } else {
                    jit.compile(&ir, cfg)
                        .expect("tier2 compile")
                        .execute(ExBudget::unlimited())
                        .value
                        .is_err()
                };
                assert!(t2_trapped, "tier2 must trap (lazy={lazy}): {src}");
            }
        }
    }

    /// Flow-sensitive dominating fixnum refinement: a base pointer reused
    /// across many constant-displacement loads/stores agrees bit-for-bit
    /// (value and budget) in both modes.
    #[test]
    fn flow_mem_displacement_parity() {
        // base = 512; store i at base+4i, then reload and sum (4 rounds).
        let mut body = "(con integer 0)".to_string();
        for i in 0..4 {
            let a = 512 + 4 * i;
            body = format!(
                "[(lam _ {body}) [[(builtin memStore32) (con integer {a})] (con integer {})]]",
                100 + i
            );
        }
        let mut sum = "(con integer 0)".to_string();
        for i in 0..4 {
            let a = 512 + 4 * i;
            sum = format!("[[(builtin addInteger) [(builtin memLoadI32) (con integer {a})]] {sum}]");
        }
        let src = format!("(program 1.1.0 [(lam _ {sum}) {body}])");
        full_agreement(&src, int_out(100 + 101 + 102 + 103));
    }

    /// Z-combinator self-loop: `outer = lam self -> lam n -> if n == 0 then
    /// 42 else [[self self] (n - 1)]`, applied to itself. The inner lambda
    /// is the loop body (`Env(0)` is the wrapper) and the tail self-call
    /// becomes a native backedge with exact budget parity, budgeted and
    /// unbudgeted.
    #[test]
    fn zloop_self_call_parity() {
        let countdown = "(lam self (lam n (force [[[(force (builtin ifThenElse)) [[(builtin equalsInteger) n] (con integer 0)]] (delay (con integer 42))] (delay [[self self] [[(builtin subtractInteger) n] (con integer 1)]])])))";
        for start in [0, 1, 5] {
            let src = format!("(program 1.1.0 [[{countdown} {countdown}] (con integer {start})])");
            full_agreement(&src, int_out(42));
        }
    }

    /// Z-loop guard mismatch: the same wrapper-shaped function applied to a
    /// non-wrapper value takes the cold slow path with identical results.
    /// Here `s` is the identity closure, so `[[s s] 99]` is just `99`.
    #[test]
    fn zloop_guard_mismatch_parity() {
        let body = "(lam s (lam n [[s s] n]))";
        let id = "(lam x x)";
        let src =
            format!("(program 1.1.0 [[[{body} {id}] (con integer 7)] (con integer 99)])");
        // Inner call: s = id closure, n = 7 -> [[id id] 7] = 7 (slow path).
        // Outer call: s = 7 (integer!), n = 99 -> [[7 7] 99] traps.
        let prog = parse_program(&src).expect("parse");
        let cfg = JitConfig {
            track_budget: true,
            capture_clif: false,
            opt_level: OptLevel::Speed,
        };
        let jit = JitEngine::new().expect("jit engine");
        let base_trapped = jit
            .compile_baseline(FlatAst::from_program(&prog), cfg)
            .expect("baseline compile")
            .execute(ExBudget::unlimited())
            .value
            .is_err();
        assert!(base_trapped, "baseline must trap applying an integer");
        let ir = lower_program(&prog).expect("lower");
        for lazy in [false, true] {
            let t2_trapped = if lazy {
                jit.compile_lazy(ir.clone(), cfg)
                    .expect("lazy compile")
                    .execute(ExBudget::unlimited())
                    .value
                    .is_err()
            } else {
                jit.compile(&ir, cfg)
                    .expect("tier2 compile")
                    .execute(ExBudget::unlimited())
                    .value
                    .is_err()
            };
            assert!(t2_trapped, "tier2 must trap too (lazy={lazy})");
        }
        // Slow-path success: s = id closure returns its argument untouched.
        let src = format!("(program 1.1.0 [{body} {id}])");
        let prog = parse_program(&src).expect("parse");
        let base_val = jit
            .compile_baseline(FlatAst::from_program(&prog), cfg)
            .expect("baseline compile")
            .execute(ExBudget::unlimited())
            .value
            .expect("baseline value");
        let t2_val = jit
            .compile(&lower_program(&prog).expect("lower"), cfg)
            .expect("tier2 compile")
            .execute(ExBudget::unlimited())
            .value
            .expect("tier2 value");
        assert_eq!(base_val, t2_val, "slow-path closure value parity");
    }

    /// Z-loop guard with a fixnum `Env(0)`: the entry guard branches on
    /// the tag BEFORE dereferencing, so a tagged fixnum can never be used
    /// as a heap pointer (no segfault) — the slow path applies the
    /// integer and traps exactly like the baseline.
    #[test]
    fn zloop_guard_fixnum_env_parity() {
        // Wrapper-shaped body applied to `(con integer 5)`: `Env(0)` is a
        // fixnum, so the inner `[[5 5] 0]` must trap (never segfault).
        let src =
            "(program 1.1.0 [[(lam s (lam n [[s s] n])) (con integer 5)] (con integer 0)])";
        let prog = parse_program(src).expect("parse");
        let cfg = JitConfig {
            track_budget: true,
            capture_clif: false,
            opt_level: OptLevel::Speed,
        };
        let jit = JitEngine::new().expect("jit engine");
        let base_trapped = jit
            .compile_baseline(FlatAst::from_program(&prog), cfg)
            .expect("baseline compile")
            .execute(ExBudget::unlimited())
            .value
            .is_err();
        assert!(base_trapped, "baseline must trap applying an integer");
        let ir = lower_program(&prog).expect("lower");
        for lazy in [false, true] {
            let t2_trapped = if lazy {
                jit.compile_lazy(ir.clone(), cfg)
                    .expect("lazy compile")
                    .execute(ExBudget::unlimited())
                    .value
                    .is_err()
            } else {
                jit.compile(&ir, cfg)
                    .expect("tier2 compile")
                    .execute(ExBudget::unlimited())
                    .value
                    .is_err()
            };
            assert!(t2_trapped, "tier2 must trap too (lazy={lazy})");
        }
    }

    /// Z-loop fallback evaluation order: on guard mismatch the inner
    /// `Apply(Env(0), Env(0))` runs (and traps) BEFORE `next_arg` is
    /// evaluated, exactly like standard UPLC call-by-value. A `trace`
    /// inside `next_arg` must never fire when the inner apply traps.
    #[test]
    fn zloop_fallback_eval_order_parity() {
        // `s` is an integer, so the inner `[[s s] ...]` traps; the
        // `trace` in `next_arg` must never run on any engine.
        let body = "(lam s (lam n [[s s] [[(builtin trace) (con string \"next\") n]]]))";
        let src = format!("(program 1.1.0 [[{body} (con integer 7)] (con integer 0)])");
        let prog = parse_program(&src).expect("parse");
        let cfg = JitConfig {
            track_budget: true,
            capture_clif: false,
            opt_level: OptLevel::Speed,
        };
        let jit = JitEngine::new().expect("jit engine");
        let base = jit
            .compile_baseline(FlatAst::from_program(&prog), cfg)
            .expect("baseline compile")
            .execute(ExBudget::unlimited());
        assert!(base.value.is_err(), "baseline must trap applying an integer");
        assert!(base.logs.is_empty(), "baseline must not run next_arg: {base:?}");
        let ir = lower_program(&prog).expect("lower");
        for lazy in [false, true] {
            let t2 = if lazy {
                jit.compile_lazy(ir.clone(), cfg)
                    .expect("lazy compile")
                    .execute(ExBudget::unlimited())
            } else {
                jit.compile(&ir, cfg)
                    .expect("tier2 compile")
                    .execute(ExBudget::unlimited())
            };
            let tag = if lazy { "lazy" } else { "tier2" };
            assert!(t2.value.is_err(), "{tag} must trap too");
            assert!(t2.logs.is_empty(), "{tag} must not run next_arg: {t2:?}");
        }
    }

    /// Trap parity helper for the tests below: the baseline must trap, and
    /// both Tier-2 paths (eager + lazy) must compile and trap with the same
    /// budgeted spend and logs.
    fn trap_parity(src: &str) {
        let prog = parse_program(src).unwrap_or_else(|e| panic!("parse {src}: {e}"));
        let cfg = JitConfig {
            track_budget: true,
            capture_clif: false,
            opt_level: OptLevel::Speed,
        };
        let jit = JitEngine::new().expect("jit engine");
        let base = jit
            .compile_baseline(FlatAst::from_program(&prog), cfg)
            .expect("baseline compile")
            .execute(ExBudget::unlimited());
        assert!(base.value.is_err(), "baseline must trap: {src}");
        let ir = lower_program(&prog).expect("lower");
        for lazy in [false, true] {
            let t2 = if lazy {
                jit.compile_lazy(ir.clone(), cfg)
                    .unwrap_or_else(|e| panic!("lazy compile {src}: {e}"))
                    .execute(ExBudget::unlimited())
            } else {
                jit.compile(&ir, cfg)
                    .unwrap_or_else(|e| panic!("tier2 compile {src}: {e}"))
                    .execute(ExBudget::unlimited())
            };
            let tag = if lazy { "lazy" } else { "tier2" };
            assert!(t2.value.is_err(), "{tag} must trap: {src}");
            assert_eq!(t2.budget_spent, base.budget_spent, "{tag} trap budget parity for {src}");
            assert_eq!(t2.logs, base.logs, "{tag} trap logs parity for {src}");
        }
    }

    /// Z-loop with a diverging `next` argument (`(error)`): the fast block
    /// terminates in the error, but compilation must still succeed (the
    /// already-referenced slow block must be emitted and sealed) and the
    /// result must trap like the baseline.
    #[test]
    fn zloop_divergent_next_arg_parity() {
        let body = "(lam s (lam n [[s s] (error)]))";
        let src = format!("(program 1.1.0 [[{body} {body}] (con integer 0)])");
        // Compile must not panic on the unsealed slow block; execution traps.
        let prog = parse_program(&src).expect("parse");
        let cfg = JitConfig {
            track_budget: true,
            capture_clif: false,
            opt_level: OptLevel::Speed,
        };
        let jit = JitEngine::new().expect("jit engine");
        let base = jit
            .compile_baseline(FlatAst::from_program(&prog), cfg)
            .expect("baseline compile")
            .execute(ExBudget::unlimited());
        assert!(base.value.is_err(), "baseline must trap on (error)");
        let ir = lower_program(&prog).expect("lower");
        for lazy in [false, true] {
            let t2 = if lazy {
                jit.compile_lazy(ir.clone(), cfg)
                    .expect("lazy compile must succeed despite divergent next arg")
                    .execute(ExBudget::unlimited())
            } else {
                jit.compile(&ir, cfg)
                    .expect("tier2 compile must succeed despite divergent next arg")
                    .execute(ExBudget::unlimited())
            };
            let tag = if lazy { "lazy" } else { "tier2" };
            assert!(t2.value.is_err(), "{tag} must trap on (error)");
            assert_eq!(t2.value, base.value, "{tag} trap kind parity for {src}");
            assert_eq!(
                t2.budget_spent, base.budget_spent,
                "{tag} exact budgeted parity for {src}: tier2 {:?} vs baseline {:?}",
                t2.budget_spent, base.budget_spent
            );
            assert!(t2.logs.is_empty(), "{tag} logs must be empty: {t2:?}");
        }
        // Astra's exact probe and the finite-budget boundary one step
        // short of the (error) charge: exhaustion must beat ExplicitError
        // identically to the baseline.
        trap_parity(&src);
        trap_parity("(program 1.1.0 [(lam w [[w w] (con integer 0)]) (lam s (lam n [[s s] (error)]))])");
        tight_budget_trap_parity(&src);
        tight_budget_trap_parity(
            "(program 1.1.0 [(lam w [[w w] (con integer 0)]) (lam s (lam n [[s s] (error)]))])",
        );
    }

    /// With a CPU budget exactly one step (`STEP_CPU`) short of the total
    /// unlimited spend, execution must exhaust the budget at the final
    /// `(error)` step: the baseline returns `OutOfBudget`, and both Tier-2
    /// paths must return the identical error with identical spend.
    fn tight_budget_trap_parity(src: &str) {
        let prog = parse_program(src).unwrap_or_else(|e| panic!("parse {src}: {e}"));
        let cfg = JitConfig {
            track_budget: true,
            capture_clif: false,
            opt_level: OptLevel::Speed,
        };
        let jit = JitEngine::new().expect("jit engine");
        let base_full = jit
            .compile_baseline(FlatAst::from_program(&prog), cfg)
            .expect("baseline compile")
            .execute(ExBudget::unlimited());
        assert!(base_full.value.is_err(), "baseline must trap unlimited: {src}");
        let tight = ExBudget::new(
            base_full.budget_spent.cpu - cost::STEP_CPU,
            base_full.budget_spent.mem,
        );
        let base = jit
            .compile_baseline(FlatAst::from_program(&prog), cfg)
            .expect("baseline compile")
            .execute(tight);
        assert_eq!(
            base.value,
            Err(EvalError::OutOfBudget),
            "baseline tight budget must exhaust before (error): {src} spent {:?}",
            base.budget_spent
        );
        let ir = lower_program(&prog).expect("lower");
        for lazy in [false, true] {
            let t2 = if lazy {
                jit.compile_lazy(ir.clone(), cfg)
                    .unwrap_or_else(|e| panic!("lazy compile {src}: {e}"))
                    .execute(tight)
            } else {
                jit.compile(&ir, cfg)
                    .unwrap_or_else(|e| panic!("tier2 compile {src}: {e}"))
                    .execute(tight)
            };
            let tag = if lazy { "lazy" } else { "tier2" };
            assert_eq!(
                t2.value, base.value,
                "{tag} tight-budget trap kind parity for {src}"
            );
            assert_eq!(
                t2.budget_spent, base.budget_spent,
                "{tag} tight-budget spend parity for {src}"
            );
            assert_eq!(t2.logs, base.logs, "{tag} tight-budget logs parity for {src}");
        }
    }

    /// Z-loop with `AddSteps` wrappers around the inner `[self self]`
    /// (`force (delay ...)` cancellation): the wrapper steps must be
    /// charged exactly once on BOTH the fast backedge path and the cold
    /// guard-mismatch slow path, with exact budgeted parity.
    #[test]
    fn zloop_wrapped_addsteps_budget_parity() {
        // Fast path: countdown through the native backedge.
        let countdown = "(lam self (lam n (force [[[(force (builtin ifThenElse)) [[(builtin equalsInteger) n] (con integer 0)]] (delay (con integer 42))] (delay [(force (delay [self self])) [[(builtin subtractInteger) n] (con integer 1)]])])))";
        for start in [0, 3] {
            let src = format!("(program 1.1.0 [[{countdown} {countdown}] (con integer {start})])");
            full_agreement(&src, int_out(42));
        }
        // Slow path (guard mismatch): `s` is the identity closure, so
        // `[[s s] 99]` with the wrapped inner apply evaluates to 99.
        let body = "(lam s (lam n [(force (delay [s s])) n]))";
        let id = "(lam x x)";
        let src = format!("(program 1.1.0 [[{body} {id}] (con integer 99)])");
        full_agreement(&src, int_out(99));
    }

    /// Nested `IfThenElse(EqualsInteger(IfThenElse(...), 1), ...)` fusion
    /// must evaluate the innermost condition exactly once: a `trace` in it
    /// fires once, and value + budget match the baseline.
    #[test]
    fn if01_nested_single_eval_parity() {
        for (x_val, expected) in [(3, 10), (2, 20)] {
            let x = format!(
                "[[(builtin i32Add) [[(force (builtin trace)) (con string \"once\") (con integer {x_val})]] (con integer 0)]]"
            );
            let cmp1 = format!("[[(builtin equalsInteger) {x}] (con integer 3)]");
            let if01 = |cond: &str| {
                format!(
                    "(force [[[(force (builtin ifThenElse)) {cond}] (delay (con integer 1))] (delay (con integer 0))])"
                )
            };
            let eq2 = format!("[[(builtin equalsInteger) {}] (con integer 1)]", if01(&cmp1));
            let eq3 = format!("[[(builtin equalsInteger) {}] (con integer 1)]", if01(&eq2));
            let outer = format!(
                "(force [[[(force (builtin ifThenElse)) {eq3}] (delay (con integer 10))] (delay (con integer 20))])"
            );
            let src = format!("(program 1.1.0 {outer})");
            budgeted_agreement(&src, int_out(expected));
            // Exactly one trace firing per engine (eager + lazy + baseline).
            let prog = parse_program(&src).expect("parse");
            let cfg = JitConfig {
                track_budget: true,
                capture_clif: false,
                opt_level: OptLevel::Speed,
            };
            let jit = JitEngine::new().expect("jit engine");
            let base = jit
                .compile_baseline(FlatAst::from_program(&prog), cfg)
                .expect("baseline compile")
                .execute(ExBudget::unlimited());
            assert_eq!(base.logs, vec!["once".to_string()], "baseline trace count for {src}");
            let ir = lower_program(&prog).expect("lower");
            for lazy in [false, true] {
                let t2 = if lazy {
                    jit.compile_lazy(ir.clone(), cfg)
                        .expect("lazy compile")
                        .execute(ExBudget::unlimited())
                } else {
                    jit.compile(&ir, cfg)
                        .expect("tier2 compile")
                        .execute(ExBudget::unlimited())
                };
                let tag = if lazy { "lazy" } else { "tier2" };
                assert_eq!(t2.value, Ok(int_out(expected)), "{tag} nested if01 value for {src}");
                assert_eq!(t2.budget_spent, base.budget_spent, "{tag} nested if01 budget for {src}");
                assert_eq!(t2.logs, vec!["once".to_string()], "{tag} trace must fire exactly once for {src}");
            }
        }
    }

    /// Flow learning through a `Let` add-origin: `p = x + 16` proven by a
    /// successful `MemLoadI32(p)` must also prove `x`, so the displaced
    /// `MemLoadI32(x + 20)` agrees exactly (value + budget) for valid,
    /// out-of-bounds, and BigInt addresses.
    #[test]
    fn flow_let_add_origin_parity() {
        let load = "[(lam p [[(builtin addInteger) [(builtin memLoadI32) p]] [(builtin memLoadI32) [[(builtin addInteger) x] (con integer 20)]]]) [[(builtin addInteger) x] (con integer 16)]]";
        let store1 = "[[(builtin memStore32) (con integer 528)] (con integer 111)]";
        let store2 = "[[(builtin memStore32) (con integer 532)] (con integer 222)]";
        // Valid: x = 512, p = 528 (111), x + 20 = 532 (222).
        let src = format!(
            "(program 1.1.0 [(lam x [(lam _ [(lam _ {load}) {store2}]) {store1}]) (con integer 512)])"
        );
        full_agreement(&src, int_out(111 + 222));
        // OOB: x = 33554412, p = 33554428 loads OK (last word), x + 20 =
        // 33554432 is one past the 32 MiB memory and traps.
        let src = format!(
            "(program 1.1.0 [(lam x [(lam _ [(lam _ {load}) {store2}]) {store1}]) (con integer 33554412)])"
        );
        trap_parity(&src);
        // BigInt address: x is far outside fixnum range; `p` traps.
        let src = format!(
            "(program 1.1.0 [(lam x [(lam _ [(lam _ {load}) {store2}]) {store1}]) (con integer 1180591620717411303424)])"
        );
        trap_parity(&src);
    }

    /// Direct `Apply(MakeClosure(...), arg)` fast path: 0 captures and
    /// with captures, in tail and non-tail positions, plus a trapping
    /// argument — all with exact value + budgeted parity.
    #[test]
    fn direct_apply_make_closure_parity() {

        // 0 captures, tail position (program body is the apply).
        full_agreement(
            "(program 1.1.0 [(force (delay (lam y y))) (con integer 7)])",
            int_out(7),
        );
        // 0 captures, non-tail position (apply feeds `addInteger`).
        full_agreement(
            "(program 1.1.0 [[(builtin addInteger) [(force (delay (lam y y))) (con integer 7)]] (con integer 1)])",
            int_out(8),
        );
        // With captures, tail position: `(10 + 7)` inside the closure.
        full_agreement(
            "(program 1.1.0 [(lam a [(force (delay (lam y [[(builtin addInteger) a] y]))) (con integer 7)]) (con integer 10)])",
            int_out(17),
        );
        // With captures, non-tail position.
        full_agreement(
            "(program 1.1.0 [(lam a [[(builtin addInteger) [(force (delay (lam y [[(builtin addInteger) a] y]))) (con integer 7)]] (con integer 1)]) (con integer 10)])",
            int_out(18),
        );
        // Trapping argument, tail and non-tail: the `MakeClosure` charge
        // must land before the argument evaluates on both paths.
        trap_parity("(program 1.1.0 [(force (delay (lam y y))) (error)])");
        trap_parity(
            "(program 1.1.0 [[(builtin addInteger) [(force (delay (lam y y))) (error)]] (con integer 1)])",
        );
    }

    /// `EqualsInteger(k, IfThenElse(c, 1, 0))` fusion must charge every
    /// step that precedes `c` in UPLC left-to-right order (outer wrappers,
    /// the left literal when it is first, and the `IfThenElse` wrappers)
    /// *before* `c` evaluates, so a diverging `c` keeps exact budgeted
    /// parity and a tight finite budget exhausts before the trap on both
    /// operand orders.
    #[test]
    fn if01_divergent_cond_budget_parity() {
        // Direct `(error)` operand: `c` is not raw-provable, fusion bails
        // and the boxed/raw fallback must still charge identically.
        let cmp_direct = "[[(builtin equalsInteger) (error)] (con integer 0)]".to_string();
        // Proven-range operand that diverges during raw emission:
        // `IfThenElse(EqualsInteger((error), 0), 1, 2)` has a proven
        // 1..=2 range, so `c = EqualsInteger(that, 0)` is raw-provable and
        // fusion is committed before `c` diverges.
        let diverging = "(force [[[(force (builtin ifThenElse)) [[(builtin equalsInteger) (error)] (con integer 0)]] (delay (con integer 1))] (delay (con integer 2))])";
        let cmp_proven = format!("[[(builtin equalsInteger) {diverging}] (con integer 0)]");
        let if01 = |cmp: &str| {
            format!(
                "(force [[[(force (builtin ifThenElse)) {cmp}] (delay (con integer 1))] (delay (con integer 0))])"
            )
        };
        for cmp in [&cmp_direct, &cmp_proven] {
            for cond in [
                // a == 1: `EqualsInteger(1, IfThenElse(c, 1, 0))`
                format!("[[(builtin equalsInteger) (con integer 1)] {}]", if01(cmp)),
                // a == 0: `EqualsInteger(IfThenElse(c, 1, 0), 1)`
                format!("[[(builtin equalsInteger) {}] (con integer 1)]", if01(cmp)),
                // Inverted compared constant variants.
                format!("[[(builtin equalsInteger) (con integer 0)] {}]", if01(cmp)),
                format!("[[(builtin equalsInteger) {}] (con integer 0)]", if01(cmp)),
            ] {
                let src = format!(
                    "(program 1.1.0 (force [[[(force (builtin ifThenElse)) {cond}] (delay (con integer 10))] (delay (con integer 20))]))"
                );
                trap_parity(&src);
                tight_budget_trap_parity(&src);
            }
        }
    }

    /// `InlineCase` inside an inlined body (`MakeDelay` join and
    /// `Case.direct`) must bind its field locals through `map_local`:
    /// callee local 0 receives the field value and caller local 0 (live
    /// across the inlined body) is never clobbered.
    #[test]
    fn inline_case_inside_inlined_body_parity() {
        use crate::ir::{InlineCaseBranch, IrCaseBranch};
        let cfg = JitConfig {
            track_budget: true,
            capture_clif: false,
            opt_level: OptLevel::Speed,
        };
        let jit = JitEngine::new().expect("jit engine");
        let inline_case = |field: i64| IrExpr::InlineCase {
            scrutinee: Box::new(IrExpr::Constr {
                tag: 0,
                fields: vec![IrExpr::Fixnum(field)],
            }),
            branches: vec![InlineCaseBranch {
                field_locals: vec![0],
                body: Box::new(IrExpr::Var(VarRef::Local(0))),
                fallback: Some(Box::new(IrExpr::Error)),
            }],
        };
        let func = |id, kind, env_len, num_locals, body| IrFunc {
            id,
            kind,
            param: None,
            env_len,
            num_locals,
            body,
            readback: None,
        };
        let check = |ir: &IrModule, expected: i128, tag: &str| {
            for lazy in [false, true] {
                let t2 = if lazy {
                    jit.compile_lazy(ir.clone(), cfg)
                        .unwrap_or_else(|e| panic!("{tag} lazy compile: {e}"))
                        .execute(ExBudget::unlimited())
                } else {
                    jit.compile(ir, cfg)
                        .unwrap_or_else(|e| panic!("{tag} tier2 compile: {e}"))
                        .execute(ExBudget::unlimited())
                };
                assert_eq!(t2.value, Ok(int_out(expected)), "{tag} lazy={lazy} value");
            }
        };

        // Variant A: MakeDelay join body. Caller local 0 = 111 (captured
        // as Env(0)); the delay body returns Env(0) + InlineCase field.
        // Expected 111 + 222 = 333.
        let delay_body = IrExpr::SaturatedBuiltin {
            builtin: Builtin::AddInteger,
            steps: 1,
            args: vec![IrExpr::Var(VarRef::Env(0)), inline_case(222)],
        };
        let module_a = IrModule {
            entry: 0,
            constants: vec![],
            functions: vec![
                func(
                    0,
                    FuncKind::Entry,
                    0,
                    2,
                    IrExpr::Let {
                        local: 0,
                        rhs: Box::new(IrExpr::Fixnum(111)),
                        steps: 1,
                        body: Box::new(IrExpr::Let {
                            local: 1,
                            rhs: Box::new(IrExpr::MakeDelay {
                                func_id: 1,
                                captures: vec![VarRef::Local(0)],
                            }),
                            steps: 1,
                            body: Box::new(IrExpr::Force {
                                expr: Box::new(IrExpr::Var(VarRef::Local(1))),
                            }),
                        }),
                    },
                ),
                func(1, FuncKind::Delay, 1, 1, delay_body),
            ],
        };
        check(&module_a, 333, "delay-join");

        // Variant B: Case.direct inlined body. Caller local 0 = 111 is
        // live across the case (read again after it); the case target
        // returns Env(0) + InlineCase field (333), so the total is
        // 111 + (111 + 333) = 555.
        let case_body = IrExpr::SaturatedBuiltin {
            builtin: Builtin::AddInteger,
            steps: 1,
            args: vec![IrExpr::Var(VarRef::Env(0)), inline_case(333)],
        };
        let module_b = IrModule {
            entry: 0,
            constants: vec![],
            functions: vec![
                func(
                    0,
                    FuncKind::Entry,
                    0,
                    1,
                    IrExpr::Let {
                        local: 0,
                        rhs: Box::new(IrExpr::Fixnum(111)),
                        steps: 1,
                        body: Box::new(IrExpr::SaturatedBuiltin {
                            builtin: Builtin::AddInteger,
                            steps: 1,
                            args: vec![
                                IrExpr::Var(VarRef::Local(0)),
                                IrExpr::Case {
                                    scrutinee: Box::new(IrExpr::Constr {
                                        tag: 0,
                                        fields: vec![IrExpr::Fixnum(222)],
                                    }),
                                    branches: vec![IrCaseBranch {
                                        direct: Some(DirectCaseTarget {
                                            func_id: 1,
                                            arity: 1,
                                            captures: vec![VarRef::Local(0)],
                                        }),
                                        fallback: IrExpr::Error,
                                    }],
                                },
                            ],
                        }),
                    },
                ),
                func(1, FuncKind::CaseTarget(1), 1, 1, case_body),
            ],
        };
        check(&module_b, 555, "case-direct");
    }

    /// Bulk-memory fast helpers must reject addresses/lengths outside
    /// `0..=u32::MAX` exactly like the generic `mem_addr`, even when the
    /// linear memory is large enough that the raw range would fit.
    #[test]
    fn mem_fast_u32_bounds_parity() {
        // Source-level parity at the default memory size.
        trap_parity("(program 1.1.0 [[[(builtin memSet) (con integer 4294967296)] (con integer 0)] (con integer 0)])");
        trap_parity("(program 1.1.0 [[[(builtin memCopy) (con integer 4294967296)] (con integer 0)] (con integer 0)])");
        trap_parity("(program 1.1.0 [[[(builtin memMove) (con integer 4294967296)] (con integer 0)] (con integer 0)])");

        // Direct helper level with a pretend 4 GiB linear memory: the
        // generic path rejects 2^32 via `mem_addr`, so the fast helpers
        // must fall back instead of succeeding on a zero-length range.
        use crate::runtime::encode_fixnum;
        let big = 1i64 << 32;
        let mut ctx = RuntimeCtx::new(ExBudget::unlimited(), false, &[]);
        ctx.linear_mem_len = big as usize;
        let enc = encode_fixnum;
        let zero = enc(0);
        let set_dst = unsafe { rt_mem_set_fast(&mut ctx, enc(big), zero, zero) };
        assert_eq!(set_dst, VAL_ERR, "MemSet dst=2^32 must reject like mem_addr");
        assert!(ctx.error.is_some(), "MemSet dst=2^32 must set the builtin error");
        let copy_dst = unsafe { rt_mem_copy_fast(&mut ctx, enc(big), zero, zero) };
        assert_eq!(copy_dst, VAL_ERR, "MemCopy dst=2^32 must reject like mem_addr");
        let move_dst = unsafe { rt_mem_move_fast(&mut ctx, enc(big), zero, zero) };
        assert_eq!(move_dst, VAL_ERR, "MemMove dst=2^32 must reject like mem_addr");
        let copy_src = unsafe { rt_mem_copy_fast(&mut ctx, zero, enc(big), zero) };
        assert_eq!(copy_src, VAL_ERR, "MemCopy src=2^32 must reject like mem_addr");
        let set_len = unsafe { rt_mem_set_fast(&mut ctx, zero, zero, enc(big)) };
        assert_eq!(set_len, VAL_ERR, "MemSet len=2^32 must reject like mem_addr");
        let copy_len = unsafe { rt_mem_copy_fast(&mut ctx, zero, zero, enc(big)) };
        assert_eq!(copy_len, VAL_ERR, "MemCopy len=2^32 must reject like mem_addr");
        let move_len = unsafe { rt_mem_move_fast(&mut ctx, zero, zero, enc(big)) };
        assert_eq!(move_len, VAL_ERR, "MemMove len=2^32 must reject like mem_addr");
        // In-range zero-length operations still succeed on the fast path.
        let ok = unsafe { rt_mem_set_fast(&mut ctx, zero, zero, zero) };
        assert_eq!(ok, VAL_UNIT, "MemSet(0,0,0) must succeed");
    }
}
