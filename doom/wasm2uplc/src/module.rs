//! Wasm module parsing into an owned, lowerer-friendly structure.
//!
//! `wasmparser::Operator` borrows the code bytes (notably `BrTable`), so
//! operators are converted on parse into the owned [`Op`] enum. Anything
//! without a conversion arm fails with [`LowerError::Unsupported`] naming
//! the operator, which keeps the supported set explicit and auditable.

use std::collections::BTreeMap;
use std::fmt;

use wasmparser::{
    BlockType, CompositeInnerType, ConstExpr, DataKind, ElementItems, ExternalKind, MemoryType,
    Operator, Parser, Payload, TableType, TypeRef, ValType,
};

#[derive(Debug, Clone)]
pub enum LowerError {
    Parse(String),
    Unsupported(String),
    Link(String),
}

impl fmt::Display for LowerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LowerError::Parse(m) => write!(f, "wasm parse error: {m}"),
            LowerError::Unsupported(m) => write!(f, "unsupported: {m}"),
            LowerError::Link(m) => write!(f, "lowering link error: {m}"),
        }
    }
}

impl std::error::Error for LowerError {}

pub type Result<T> = std::result::Result<T, LowerError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    I32,
    I64,
    F32,
    F64,
}

impl Ty {
    pub fn from_wasm(t: ValType) -> Result<Self> {
        Ok(match t {
            ValType::I32 => Ty::I32,
            ValType::I64 => Ty::I64,
            ValType::F32 => Ty::F32,
            ValType::F64 => Ty::F64,
            other => {
                return Err(LowerError::Unsupported(format!(
                    "value type {other:?}"
                )))
            }
        })
    }
    /// Slot width in the shadow frame / global region.
    pub fn slot_size(self) -> usize {
        match self {
            Ty::I32 => 4,
            Ty::I64 | Ty::F32 | Ty::F64 => 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuncTy {
    pub params: Vec<Ty>,
    pub results: Vec<Ty>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockTy {
    Empty,
    Val(Ty),
    Func(u32),
}

impl BlockTy {
    pub fn from_wasm(t: BlockType) -> Result<Self> {
        Ok(match t {
            BlockType::Empty => BlockTy::Empty,
            BlockType::Type(v) => BlockTy::Val(Ty::from_wasm(v)?),
            BlockType::FuncType(i) => BlockTy::Func(i),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemArg {
    pub offset: u64,
    pub memory: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadKind {
    I32,
    I64,
    I32Load8S,
    I32Load8U,
    I32Load16S,
    I32Load16U,
    I64Load8S,
    I64Load8U,
    I64Load16S,
    I64Load16U,
    I64Load32S,
    I64Load32U,
    F32,
    F64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    I32,
    I64,
    I32Store8,
    I32Store16,
    I64Store8,
    I64Store16,
    I64Store32,
    F32,
    F64,
}

/// Owned operator set. Numeric variants are grouped; semantics live in
/// `compile.rs`.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Unreachable,
    Nop,
    Block(BlockTy),
    Loop(BlockTy),
    If(BlockTy),
    Else,
    End,
    Br(u32),
    BrIf(u32),
    BrTable { targets: Vec<u32>, default: u32 },
    Return,
    Call(u32),
    CallIndirect { ty: u32, table: u32 },
    Drop,
    Select,
    LocalGet(u32),
    LocalSet(u32),
    LocalTee(u32),
    GlobalGet(u32),
    GlobalSet(u32),
    Load { kind: LoadKind, arg: MemArg },
    Store { kind: StoreKind, arg: MemArg },
    MemorySize(u32),
    MemoryGrow(u32),
    I32Const(i32),
    I64Const(i64),
    F32Const(u32),
    F64Const(u64),
    // i32 test/comparison (45..4f)
    I32Eqz,
    I32Eq,
    I32Ne,
    I32LtS,
    I32LtU,
    I32GtS,
    I32GtU,
    I32LeS,
    I32LeU,
    I32GeS,
    I32GeU,
    // i32 arithmetic (67..78): clz ctz popcnt add sub mul div_s div_u
    // rem_s rem_u and or xor shl shr_s shr_u rotl rotr
    I32Clz,
    I32Ctz,
    I32Popcnt,
    I32Add,
    I32Sub,
    I32Mul,
    I32DivS,
    I32DivU,
    I32RemS,
    I32RemU,
    I32And,
    I32Or,
    I32Xor,
    I32Shl,
    I32ShrS,
    I32ShrU,
    I32Rotl,
    I32Rotr,
    // i64 test/comparison (50..5a)
    I64Eqz,
    I64Eq,
    I64Ne,
    I64LtS,
    I64LtU,
    I64GtS,
    I64GtU,
    I64LeS,
    I64LeU,
    I64GeS,
    I64GeU,
    // i64 arithmetic (79..8a)
    I64Clz,
    I64Ctz,
    I64Popcnt,
    I64Add,
    I64Sub,
    I64Mul,
    I64DivS,
    I64DivU,
    I64RemS,
    I64RemU,
    I64And,
    I64Or,
    I64Xor,
    I64Shl,
    I64ShrS,
    I64ShrU,
    I64Rotl,
    I64Rotr,
    // f32 (8c..98 subset) / f64 (a7..b0 subset): abs neg ceil floor trunc
    // nearest sqrt add sub mul div min max copysign, comparisons
    F32Abs,
    F32Neg,
    F32Add,
    F32Sub,
    F32Mul,
    F32Div,
    F32Min,
    F32Max,
    F32Copysign,
    F32Eq,
    F32Ne,
    F32Lt,
    F32Gt,
    F32Le,
    F32Ge,
    F64Abs,
    F64Neg,
    F64Add,
    F64Sub,
    F64Mul,
    F64Div,
    F64Min,
    F64Max,
    F64Copysign,
    F64Eq,
    F64Ne,
    F64Lt,
    F64Gt,
    F64Le,
    F64Ge,
    // conversions
    I32WrapI64,
    I32TruncF32S,
    I32TruncF32U,
    I32TruncF64S,
    I32TruncF64U,
    I64ExtendI32S,
    I64ExtendI32U,
    I64TruncF32S,
    I64TruncF32U,
    I64TruncF64S,
    I64TruncF64U,
    F32ConvertI32S,
    F32ConvertI32U,
    F32ConvertI64S,
    F32ConvertI64U,
    F32DemoteF64,
    F64ConvertI32S,
    F64ConvertI32U,
    F64ConvertI64S,
    F64ConvertI64U,
    F64PromoteF32,
    I32ReinterpretF32,
    I64ReinterpretF64,
    F32ReinterpretI32,
    F64ReinterpretI64,
    I32Extend8S,
    I32Extend16S,
    I64Extend8S,
    I64Extend16S,
    I64Extend32S,
    I32TruncSatF32S,
    I32TruncSatF32U,
    I32TruncSatF64S,
    I32TruncSatF64U,
    I64TruncSatF32S,
    I64TruncSatF32U,
    I64TruncSatF64S,
    I64TruncSatF64U,
    // bulk memory (fc)
    MemoryInit { data: u32, mem: u32 },
    DataDrop(u32),
    MemoryCopy { dst: u32, src: u32 },
    MemoryFill(u32),
    TableInit { elem: u32, table: u32 },
    ElemDrop(u32),
    TableCopy { dst: u32, src: u32 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Instr {
    Op(Op),
    Block { ty: BlockTy, body: Vec<Instr> },
    Loop { ty: BlockTy, body: Vec<Instr> },
    If { ty: BlockTy, then: Vec<Instr>, els: Vec<Instr> },
}

#[derive(Debug, Clone)]
pub struct FuncBody {
    /// Declared locals only (params come from the type).
    pub locals: Vec<Ty>,
    pub instrs: Vec<Instr>,
    /// Raw debug names counted by the census (operator variant names).
    pub op_names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct GlobalDef {
    pub ty: Ty,
    pub mutable: bool,
    pub imported: bool,
    /// Constant init expression operators (empty for imports).
    pub init_ops: Vec<Op>,
}

#[derive(Debug, Clone)]
pub struct ElemDef {
    pub table: u32,
    pub offset_ops: Vec<Op>,
    /// Function indices (passive segments are still recorded).
    pub funcs: Vec<u32>,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct DataDef {
    pub mem: u32,
    pub offset_ops: Vec<Op>,
    pub data: Vec<u8>,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct TableDef {
    pub initial: u64,
    pub maximum: Option<u64>,
    pub imported: bool,
}

#[derive(Debug, Clone)]
pub struct MemoryDef {
    pub initial_pages: u64,
    pub maximum_pages: Option<u64>,
    pub memory64: bool,
    pub imported: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportKindOwned {
    Func,
    Table,
    Memory,
    Global,
}

#[derive(Debug, Clone)]
pub struct Module {
    pub types: Vec<FuncTy>,
    /// Type index per declared function by absolute function index
    /// (imports first, in index order).
    pub func_ty: Vec<u32>,
    pub func_imports: usize,
    pub code: Vec<FuncBody>,
    pub globals: Vec<GlobalDef>,
    pub tables: Vec<TableDef>,
    pub memories: Vec<MemoryDef>,
    pub elems: Vec<ElemDef>,
    pub datas: Vec<DataDef>,
    pub exports: Vec<(String, ExportKindOwned, u32)>,
    pub data_count: Option<u32>,
}

impl Module {
    pub fn func_type(&self, func: u32) -> Result<&FuncTy> {
        let ti = self
            .func_ty
            .get(func as usize)
            .ok_or_else(|| LowerError::Link(format!("function index {func} out of range")))?;
        self.types
            .get(*ti as usize)
            .ok_or_else(|| LowerError::Link(format!("type index {ti} out of range")))
    }

    pub fn export_func(&self, name: &str) -> Option<u32> {
        self.exports
            .iter()
            .find(|(n, k, _)| n == name && *k == ExportKindOwned::Func)
            .map(|(_, _, i)| *i)
    }

    /// Declared memory size in bytes (first memory; imports included).
    pub fn declared_mem_bytes(&self) -> u64 {
        self.memories
            .first()
            .map(|m| m.initial_pages * 65536)
            .unwrap_or(65536)
    }
}

fn op_name(op: &Operator<'_>) -> String {
    let dbg = format!("{op:?}");
    dbg.split(['(', '{', ' ']).next().unwrap_or("?").to_string()
}

fn memarg(a: &wasmparser::MemArg) -> MemArg {
    MemArg {
        offset: a.offset,
        memory: a.memory,
    }
}

/// Convert one wasmparser operator into the owned [`Op`] set.
pub fn convert_op(op: Operator<'_>) -> Result<Op> {
    use Operator::*;
    Ok(match op {
        Unreachable => Op::Unreachable,
        Nop => Op::Nop,
        Block { blockty } => Op::Block(BlockTy::from_wasm(blockty)?),
        Loop { blockty } => Op::Loop(BlockTy::from_wasm(blockty)?),
        If { blockty } => Op::If(BlockTy::from_wasm(blockty)?),
        Else => Op::Else,
        End => Op::End,
        Br { relative_depth } => Op::Br(relative_depth),
        BrIf { relative_depth } => Op::BrIf(relative_depth),
        BrTable { targets } => {
            let default = targets.default();
            let mut v = Vec::new();
            for t in targets.targets() {
                let t = t.map_err(|e| LowerError::Parse(e.to_string()))?;
                v.push(t);
            }
            Op::BrTable { targets: v, default }
        }
        Return => Op::Return,
        Call { function_index } => Op::Call(function_index),
        CallIndirect { type_index, table_index } => Op::CallIndirect {
            ty: type_index,
            table: table_index,
        },
        Drop => Op::Drop,
        Select => Op::Select,
        TypedSelect { .. } => Op::Select,
        LocalGet { local_index } => Op::LocalGet(local_index),
        LocalSet { local_index } => Op::LocalSet(local_index),
        LocalTee { local_index } => Op::LocalTee(local_index),
        GlobalGet { global_index } => Op::GlobalGet(global_index),
        GlobalSet { global_index } => Op::GlobalSet(global_index),
        I32Load { memarg: a } => Op::Load { kind: LoadKind::I32, arg: memarg(&a) },
        I64Load { memarg: a } => Op::Load { kind: LoadKind::I64, arg: memarg(&a) },
        I32Load8S { memarg: a } => Op::Load { kind: LoadKind::I32Load8S, arg: memarg(&a) },
        I32Load8U { memarg: a } => Op::Load { kind: LoadKind::I32Load8U, arg: memarg(&a) },
        I32Load16S { memarg: a } => Op::Load { kind: LoadKind::I32Load16S, arg: memarg(&a) },
        I32Load16U { memarg: a } => Op::Load { kind: LoadKind::I32Load16U, arg: memarg(&a) },
        I64Load8S { memarg: a } => Op::Load { kind: LoadKind::I64Load8S, arg: memarg(&a) },
        I64Load8U { memarg: a } => Op::Load { kind: LoadKind::I64Load8U, arg: memarg(&a) },
        I64Load16S { memarg: a } => Op::Load { kind: LoadKind::I64Load16S, arg: memarg(&a) },
        I64Load16U { memarg: a } => Op::Load { kind: LoadKind::I64Load16U, arg: memarg(&a) },
        I64Load32S { memarg: a } => Op::Load { kind: LoadKind::I64Load32S, arg: memarg(&a) },
        I64Load32U { memarg: a } => Op::Load { kind: LoadKind::I64Load32U, arg: memarg(&a) },
        F32Load { memarg: a } => Op::Load { kind: LoadKind::F32, arg: memarg(&a) },
        F64Load { memarg: a } => Op::Load { kind: LoadKind::F64, arg: memarg(&a) },
        I32Store { memarg: a } => Op::Store { kind: StoreKind::I32, arg: memarg(&a) },
        I64Store { memarg: a } => Op::Store { kind: StoreKind::I64, arg: memarg(&a) },
        I32Store8 { memarg: a } => Op::Store { kind: StoreKind::I32Store8, arg: memarg(&a) },
        I32Store16 { memarg: a } => Op::Store { kind: StoreKind::I32Store16, arg: memarg(&a) },
        I64Store8 { memarg: a } => Op::Store { kind: StoreKind::I64Store8, arg: memarg(&a) },
        I64Store16 { memarg: a } => Op::Store { kind: StoreKind::I64Store16, arg: memarg(&a) },
        I64Store32 { memarg: a } => Op::Store { kind: StoreKind::I64Store32, arg: memarg(&a) },
        F32Store { memarg: a } => Op::Store { kind: StoreKind::F32, arg: memarg(&a) },
        F64Store { memarg: a } => Op::Store { kind: StoreKind::F64, arg: memarg(&a) },
        MemorySize { mem } => Op::MemorySize(mem),
        MemoryGrow { mem } => Op::MemoryGrow(mem),
        I32Const { value } => Op::I32Const(value),
        I64Const { value } => Op::I64Const(value),
        F32Const { value } => Op::F32Const(value.bits()),
        F64Const { value } => Op::F64Const(value.bits()),
        I32Eqz => Op::I32Eqz,
        I32Eq => Op::I32Eq,
        I32Ne => Op::I32Ne,
        I32LtS => Op::I32LtS,
        I32LtU => Op::I32LtU,
        I32GtS => Op::I32GtS,
        I32GtU => Op::I32GtU,
        I32LeS => Op::I32LeS,
        I32LeU => Op::I32LeU,
        I32GeS => Op::I32GeS,
        I32GeU => Op::I32GeU,
        I32Clz => Op::I32Clz,
        I32Ctz => Op::I32Ctz,
        I32Popcnt => Op::I32Popcnt,
        I32Add => Op::I32Add,
        I32Sub => Op::I32Sub,
        I32Mul => Op::I32Mul,
        I32DivS => Op::I32DivS,
        I32DivU => Op::I32DivU,
        I32RemS => Op::I32RemS,
        I32RemU => Op::I32RemU,
        I32And => Op::I32And,
        I32Or => Op::I32Or,
        I32Xor => Op::I32Xor,
        I32Shl => Op::I32Shl,
        I32ShrS => Op::I32ShrS,
        I32ShrU => Op::I32ShrU,
        I32Rotl => Op::I32Rotl,
        I32Rotr => Op::I32Rotr,
        I64Eqz => Op::I64Eqz,
        I64Eq => Op::I64Eq,
        I64Ne => Op::I64Ne,
        I64LtS => Op::I64LtS,
        I64LtU => Op::I64LtU,
        I64GtS => Op::I64GtS,
        I64GtU => Op::I64GtU,
        I64LeS => Op::I64LeS,
        I64LeU => Op::I64LeU,
        I64GeS => Op::I64GeS,
        I64GeU => Op::I64GeU,
        I64Clz => Op::I64Clz,
        I64Ctz => Op::I64Ctz,
        I64Popcnt => Op::I64Popcnt,
        I64Add => Op::I64Add,
        I64Sub => Op::I64Sub,
        I64Mul => Op::I64Mul,
        I64DivS => Op::I64DivS,
        I64DivU => Op::I64DivU,
        I64RemS => Op::I64RemS,
        I64RemU => Op::I64RemU,
        I64And => Op::I64And,
        I64Or => Op::I64Or,
        I64Xor => Op::I64Xor,
        I64Shl => Op::I64Shl,
        I64ShrS => Op::I64ShrS,
        I64ShrU => Op::I64ShrU,
        I64Rotl => Op::I64Rotl,
        I64Rotr => Op::I64Rotr,
        F32Abs => Op::F32Abs,
        F32Neg => Op::F32Neg,
        F32Add => Op::F32Add,
        F32Sub => Op::F32Sub,
        F32Mul => Op::F32Mul,
        F32Div => Op::F32Div,
        F32Min => Op::F32Min,
        F32Max => Op::F32Max,
        F32Copysign => Op::F32Copysign,
        F32Eq => Op::F32Eq,
        F32Ne => Op::F32Ne,
        F32Lt => Op::F32Lt,
        F32Gt => Op::F32Gt,
        F32Le => Op::F32Le,
        F32Ge => Op::F32Ge,
        F64Abs => Op::F64Abs,
        F64Neg => Op::F64Neg,
        F64Add => Op::F64Add,
        F64Sub => Op::F64Sub,
        F64Mul => Op::F64Mul,
        F64Div => Op::F64Div,
        F64Min => Op::F64Min,
        F64Max => Op::F64Max,
        F64Copysign => Op::F64Copysign,
        F64Eq => Op::F64Eq,
        F64Ne => Op::F64Ne,
        F64Lt => Op::F64Lt,
        F64Gt => Op::F64Gt,
        F64Le => Op::F64Le,
        F64Ge => Op::F64Ge,
        I32WrapI64 => Op::I32WrapI64,
        I32TruncF32S => Op::I32TruncF32S,
        I32TruncF32U => Op::I32TruncF32U,
        I32TruncF64S => Op::I32TruncF64S,
        I32TruncF64U => Op::I32TruncF64U,
        I64ExtendI32S => Op::I64ExtendI32S,
        I64ExtendI32U => Op::I64ExtendI32U,
        I64TruncF32S => Op::I64TruncF32S,
        I64TruncF32U => Op::I64TruncF32U,
        I64TruncF64S => Op::I64TruncF64S,
        I64TruncF64U => Op::I64TruncF64U,
        F32ConvertI32S => Op::F32ConvertI32S,
        F32ConvertI32U => Op::F32ConvertI32U,
        F32ConvertI64S => Op::F32ConvertI64S,
        F32ConvertI64U => Op::F32ConvertI64U,
        F32DemoteF64 => Op::F32DemoteF64,
        F64ConvertI32S => Op::F64ConvertI32S,
        F64ConvertI32U => Op::F64ConvertI32U,
        F64ConvertI64S => Op::F64ConvertI64S,
        F64ConvertI64U => Op::F64ConvertI64U,
        F64PromoteF32 => Op::F64PromoteF32,
        I32ReinterpretF32 => Op::I32ReinterpretF32,
        I64ReinterpretF64 => Op::I64ReinterpretF64,
        F32ReinterpretI32 => Op::F32ReinterpretI32,
        F64ReinterpretI64 => Op::F64ReinterpretI64,
        I32Extend8S => Op::I32Extend8S,
        I32Extend16S => Op::I32Extend16S,
        I64Extend8S => Op::I64Extend8S,
        I64Extend16S => Op::I64Extend16S,
        I64Extend32S => Op::I64Extend32S,
        I32TruncSatF32S => Op::I32TruncSatF32S,
        I32TruncSatF32U => Op::I32TruncSatF32U,
        I32TruncSatF64S => Op::I32TruncSatF64S,
        I32TruncSatF64U => Op::I32TruncSatF64U,
        I64TruncSatF32S => Op::I64TruncSatF32S,
        I64TruncSatF32U => Op::I64TruncSatF32U,
        I64TruncSatF64S => Op::I64TruncSatF64S,
        I64TruncSatF64U => Op::I64TruncSatF64U,
        MemoryInit { data_index, mem } => Op::MemoryInit { data: data_index, mem },
        DataDrop { data_index } => Op::DataDrop(data_index),
        MemoryCopy { dst_mem, src_mem } => Op::MemoryCopy { dst: dst_mem, src: src_mem },
        MemoryFill { mem } => Op::MemoryFill(mem),
        TableInit { elem_index, table } => Op::TableInit { elem: elem_index, table },
        ElemDrop { elem_index } => Op::ElemDrop(elem_index),
        TableCopy { dst_table, src_table } => Op::TableCopy { dst: dst_table, src: src_table },
        other => {
            return Err(LowerError::Unsupported(format!(
                "operator {} ({other:?})",
                op_name(&other)
            )))
        }
    })
}

fn const_ops(expr: &ConstExpr<'_>) -> Result<Vec<Op>> {
    let mut reader = expr.get_operators_reader();
    let mut out = Vec::new();
    while !reader.eof() {
        let op = reader
            .read()
            .map_err(|e| LowerError::Parse(e.to_string()))?;
        match op {
            Operator::End => {}
            other => out.push(convert_op(other)?),
        }
    }
    Ok(out)
}

enum Frame {
    Root(Vec<Instr>),
    Block(BlockTy, Vec<Instr>),
    Loop(BlockTy, Vec<Instr>),
    If(BlockTy, Vec<Instr>, Vec<Instr>, bool),
}

impl Frame {
    fn push(&mut self, instr: Instr) {
        match self {
            Frame::Root(v) | Frame::Block(_, v) | Frame::Loop(_, v) => v.push(instr),
            Frame::If(_, then_v, else_v, in_else) => {
                if *in_else { else_v.push(instr) } else { then_v.push(instr) }
            }
        }
    }
}

fn build_tree(ops: Vec<Op>) -> Result<Vec<Instr>> {
    let mut frames: Vec<Frame> = vec![Frame::Root(Vec::new())];
    for op in ops {
        match op {
            Op::Block(ty) => frames.push(Frame::Block(ty, Vec::new())),
            Op::Loop(ty) => frames.push(Frame::Loop(ty, Vec::new())),
            Op::If(ty) => frames.push(Frame::If(ty, Vec::new(), Vec::new(), false)),
            Op::Else => match frames.last_mut() {
                Some(Frame::If(_, _, _, in_else)) if !*in_else => *in_else = true,
                _ => return Err(LowerError::Parse("else without if".into())),
            },
            Op::End => {
                let frame = frames
                    .pop()
                    .ok_or_else(|| LowerError::Parse("unbalanced end".into()))?;
                let instr = match frame {
                    Frame::Root(_) => return Err(LowerError::Parse("unbalanced end".into())),
                    Frame::Block(ty, body) => Instr::Block { ty, body },
                    Frame::Loop(ty, body) => Instr::Loop { ty, body },
                    Frame::If(ty, then, els, _) => Instr::If { ty, then, els },
                };
                match frames.last_mut() {
                    Some(top) => top.push(instr),
                    None => return Err(LowerError::Parse("unbalanced end".into())),
                }
            }
            other => {
                let top = frames
                    .last_mut()
                    .ok_or_else(|| LowerError::Parse("no frame".into()))?;
                top.push(Instr::Op(other));
            }
        }
    }
    match frames.pop() {
        Some(Frame::Root(v)) if frames.is_empty() => Ok(v),
        _ => Err(LowerError::Parse("unclosed blocks at function end".into())),
    }
}

/// Parse a whole wasm module. May fail with `Unsupported` for operators
/// outside the owned set (the census mode uses this deliberately).
pub fn parse_module(bytes: &[u8]) -> Result<Module> {
    let mut m = Module {
        types: Vec::new(),
        func_ty: Vec::new(),
        func_imports: 0,
        code: Vec::new(),
        globals: Vec::new(),
        tables: Vec::new(),
        memories: Vec::new(),
        elems: Vec::new(),
        datas: Vec::new(),
        exports: Vec::new(),
        data_count: None,
    };
    let mut declared_funcs: Vec<u32> = Vec::new();
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(|e| LowerError::Parse(e.to_string()))? {
            Payload::TypeSection(r) => {
                for group in r {
                    let group = group.map_err(|e| LowerError::Parse(e.to_string()))?;
                    for sub in group.into_types() {
                        let ft = match &sub.composite_type.inner {
                            CompositeInnerType::Func(f) => f,
                            other => {
                                return Err(LowerError::Unsupported(format!(
                                    "non-function composite type {other:?}"
                                )))
                            }
                        };
                        let params = ft
                            .params()
                            .iter()
                            .map(|t| Ty::from_wasm(*t))
                            .collect::<Result<Vec<_>>>()?;
                        let results = ft
                            .results()
                            .iter()
                            .map(|t| Ty::from_wasm(*t))
                            .collect::<Result<Vec<_>>>()?;
                        m.types.push(FuncTy { params, results });
                    }
                }
            }
            Payload::ImportSection(r) => {
                for group in r {
                    let group = group.map_err(|e| LowerError::Parse(e.to_string()))?;
                    for item in group {
                        let (_, imp) = item.map_err(|e| LowerError::Parse(e.to_string()))?;
                    match imp.ty {
                        TypeRef::Func(t) | TypeRef::FuncExact(t) => {
                            m.func_ty.push(t);
                            m.func_imports += 1;
                        }
                        TypeRef::Table(t) => m.tables.push(table_def(&t, true)),
                        TypeRef::Memory(t) => m.memories.push(memory_def(&t, true)),
                        TypeRef::Global(g) => {
                            m.globals.push(GlobalDef {
                                ty: Ty::from_wasm(g.content_type)?,
                                mutable: g.mutable,
                                imported: true,
                                init_ops: Vec::new(),
                            });
                        }
                        TypeRef::Tag(_) => {
                            return Err(LowerError::Unsupported("imported tag".into()))
                        }
                    }
                    }
                }
            }
            Payload::FunctionSection(r) => {
                for ty in r {
                    declared_funcs.push(ty.map_err(|e| LowerError::Parse(e.to_string()))?);
                }
            }
            Payload::TableSection(r) => {
                for t in r {
                    let t = t.map_err(|e| LowerError::Parse(e.to_string()))?;
                    m.tables.push(table_def(&t.ty, false));
                }
            }
            Payload::MemorySection(r) => {
                for mem in r {
                    let mem = mem.map_err(|e| LowerError::Parse(e.to_string()))?;
                    m.memories.push(memory_def(&mem, false));
                }
            }
            Payload::GlobalSection(r) => {
                for g in r {
                    let g = g.map_err(|e| LowerError::Parse(e.to_string()))?;
                    m.globals.push(GlobalDef {
                        ty: Ty::from_wasm(g.ty.content_type)?,
                        mutable: g.ty.mutable,
                        imported: false,
                        init_ops: const_ops(&g.init_expr)?,
                    });
                }
            }
            Payload::ExportSection(r) => {
                for ex in r {
                    let ex = ex.map_err(|e| LowerError::Parse(e.to_string()))?;
                    let kind = match ex.kind {
                        ExternalKind::Func => ExportKindOwned::Func,
                        ExternalKind::Table => ExportKindOwned::Table,
                        ExternalKind::Memory => ExportKindOwned::Memory,
                        ExternalKind::Global => ExportKindOwned::Global,
                        _ => continue,
                    };
                    m.exports.push((ex.name.to_string(), kind, ex.index));
                }
            }
            Payload::ElementSection(r) => {
                for seg in r {
                    let seg = seg.map_err(|e| LowerError::Parse(e.to_string()))?;
                    let funcs = seg_funcs(&seg)?;
                    let (table, active, offset_ops) = match &seg.kind {
                        wasmparser::ElementKind::Active { table_index, offset_expr } => {
                            ((*table_index).unwrap_or(0), true, const_ops(offset_expr)?)
                        }
                        wasmparser::ElementKind::Passive => (0, false, Vec::new()),
                        wasmparser::ElementKind::Declared => (0, false, Vec::new()),
                    };
                    m.elems.push(ElemDef { table, offset_ops, funcs, active });
                }
            }
            Payload::DataCountSection { count, .. } => m.data_count = Some(count),
            Payload::CodeSectionStart { .. } => {}
            Payload::CodeSectionEntry(body) => {
                let mut locals = Vec::new();
                let lr = body
                    .get_locals_reader()
                    .map_err(|e| LowerError::Parse(e.to_string()))?;
                for entry in lr {
                    let (n, ty) = entry.map_err(|e| LowerError::Parse(e.to_string()))?;
                    let ty = Ty::from_wasm(ty)?;
                    for _ in 0..n {
                        locals.push(ty);
                    }
                }
                let mut ops = Vec::new();
                let mut names = Vec::new();
                let mut or = body
                    .get_operators_reader()
                    .map_err(|e| LowerError::Parse(e.to_string()))?;
                while !or.eof() {
                    let op = or.read().map_err(|e| LowerError::Parse(e.to_string()))?;
                    names.push(op_name(&op));
                    ops.push(convert_op(op)?);
                }
                // Strip the final function-level End.
                if matches!(ops.last(), Some(Op::End)) {
                    ops.pop();
                }
                let instrs = build_tree(ops)?;
                m.code.push(FuncBody { locals, instrs, op_names: names });
            }
            Payload::DataSection(r) => {
                for d in r {
                    let d = d.map_err(|e| LowerError::Parse(e.to_string()))?;
                    let (mem, active, offset_ops) = match d.kind {
                        DataKind::Active { memory_index, offset_expr } => {
                            (memory_index, true, const_ops(&offset_expr)?)
                        }
                        DataKind::Passive => (0, false, Vec::new()),
                    };
                    m.datas.push(DataDef {
                        mem,
                        offset_ops,
                        data: d.data.to_vec(),
                        active,
                    });
                }
            }
            Payload::End(_) => {}
            Payload::Version { .. } => {}
            Payload::CustomSection(_) => {}
            Payload::UnknownSection { .. } => {}
            Payload::StartSection { .. } => {}
            Payload::TagSection(_) => {}
            other => {
                return Err(LowerError::Unsupported(format!(
                    "payload {other:?}"
                )))
            }
        }
    }
    m.func_ty.extend(declared_funcs);
    Ok(m)
}

fn table_def(t: &TableType, imported: bool) -> TableDef {
    TableDef {
        initial: t.initial,
        maximum: t.maximum,
        imported,
    }
}

fn memory_def(t: &MemoryType, imported: bool) -> MemoryDef {
    MemoryDef {
        initial_pages: t.initial,
        maximum_pages: t.maximum,
        memory64: t.memory64,
        imported,
    }
}

fn seg_funcs(seg: &wasmparser::Element<'_>) -> Result<Vec<u32>> {
    let mut out = Vec::new();
    match &seg.items {
        ElementItems::Functions(r) => {
            for f in r.clone() {
                out.push(f.map_err(|e| LowerError::Parse(e.to_string()))?);
            }
        }
        ElementItems::Expressions(_, _) => {
            return Err(LowerError::Unsupported(
                "element segment expression items".into(),
            ))
        }
    }
    Ok(out)
}

/// Operator census: variant name -> count across all function bodies.
pub fn census(m: &Module) -> BTreeMap<String, u32> {
    let mut map = BTreeMap::new();
    for f in &m.code {
        for n in &f.op_names {
            *map.entry(n.clone()).or_insert(0) += 1;
        }
    }
    map
}


