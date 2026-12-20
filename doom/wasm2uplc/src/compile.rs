//! Wasm -> UPLC lowering.
//!
//! Strategy (see the crate README for the long form):
//! - Value stack: compile-time list of UPLC terms. Every push of an
//!   impure term (loads, calls, trapping ops) is *frozen* into a fresh
//!   let-bound variable at its program point; pure terms are deferred.
//!   This gives exact wasm strict-evaluation semantics with no dynamic
//!   value stack.
//! - Locals: fixed slots in a per-call frame on a linear-memory shadow
//!   stack (top of memory), so recursion is safe and blocks/loops need
//!   no local threading. Globals: fixed slots below the shadow-stack
//!   top. The frame base is a let-bound variable per call.
//! - Structured control: each `block`/`if` gets a continuation — either
//!   a let-bound `lam` (compact, used when the continuation does not
//!   mention an enclosing loop's self variable) or an inlined copy of
//!   the rest term (required inside loops so `ir.rs` still recognizes
//!   saturated self-calls and compiles the loop as `FuncKind::Loop`).
//! - `loop`: emitted as the SelfPass combinator
//!   `((lam s. s s) (lam self. lam a1... body)) inits...` with the loop
//!   stack values as arguments (packed into one `Constr` when > 16).
//! - Functions: one balanced binary `Constr` tree built by a
//!   self-application, so $F$ functions mutually recurse through
//!   $O(\log F)$ `Case` extractions. `call_indirect` gets a second
//!   balanced dispatch tree over the table with type checks.
//! - Top level: `Constr 0 [init_fn, tick_fn, fb_info_fn]` where
//!   `init_fn` takes `Constr 0 [wad_ptr, wad_len]`, runs data-segment
//!   `memInit`s and global initialization, then calls the guest init.

use std::rc::Rc;

use num_bigint::BigInt;
use uplcrane::ast::{Builtin, Constant, Program, Term, Version};

use crate::helpers::*;
use crate::module::{
    BlockTy, FuncTy, Instr, LoadKind, LowerError, MemArg, Module, Op, Result, StoreKind, Ty,
};

#[derive(Debug, Clone)]
pub struct LowerConfig {
    /// Linear memory size the generated code assumes for its spill
    /// region (globals + shadow stack at the top). `None` = the
    /// module's declared initial memory size.
    pub mem_bytes: Option<usize>,
}

impl Default for LowerConfig {
    fn default() -> Self {
        Self { mem_bytes: None }
    }
}

/// A continuation target for fallthrough / `br`.
#[derive(Clone)]
enum Exit {
    /// Apply a let-bound continuation variable.
    Var { name: String, arity: usize },
    /// Inline rest term; `params` are substituted with branch values.
    Inline { params: Vec<String>, term: Rc<Term> },
    /// Continue a loop via its self variable.
    Loop {
        self_var: String,
        carried: usize,
        packed: bool,
    },
}

impl Exit {
    fn arity(&self) -> usize {
        match self {
            Exit::Var { arity, .. } => *arity,
            Exit::Inline { params, .. } => params.len(),
            Exit::Loop { carried, .. } => *carried,
        }
    }

    fn apply(&self, vals: &[Term]) -> Term {
        debug_assert_eq!(vals.len(), self.arity());
        match self {
            Exit::Var { name, arity } => {
                if *arity == 0 {
                    // Continuations are always lambdas (a dummy unit param
                    // at arity 0) so the rest term is not evaluated eagerly
                    // at binding time, before branch effects have run.
                    app(var(name), unit())
                } else {
                    apps(var(name), vals.to_vec())
                }
            }
            Exit::Inline { params, term } => {
                let map: Vec<(String, Term)> = params
                    .iter()
                    .cloned()
                    .zip(vals.iter().cloned())
                    .collect();
                subst(term, &map)
            }
            Exit::Loop {
                self_var, carried, ..
            } => {
                let mut args = vec![var(self_var), var(self_var)];
                if *carried == 0 {
                    args.push(unit());
                } else if matches!(self, Exit::Loop { packed: true, .. }) {
                    args.push(Term::Constr {
                        tag: 0,
                        fields: vals.to_vec(),
                    });
                } else {
                    args.extend(vals.iter().cloned());
                }
                apps(args.remove(0), args)
            }
        }
    }
}

#[derive(Clone)]
enum Label {
    Block(Exit),
    Loop {
        self_var: String,
        carried: usize,
        packed: bool,
    },
}

impl Label {
    fn to_exit(&self) -> Exit {
        match self {
            Label::Block(e) => e.clone(),
            Label::Loop {
                self_var,
                carried,
                packed,
            } => Exit::Loop {
                self_var: self_var.clone(),
                carried: *carried,
                packed: *packed,
            },
        }
    }
    fn arity(&self) -> usize {
        self.to_exit().arity()
    }
    fn loop_self(&self) -> Option<&str> {
        match self {
            Label::Loop { self_var, .. } => Some(self_var),
            _ => None,
        }
    }
}

/// Per-function budget (in term nodes) for inlined loop continuations.
/// Inlining copies the block/if rest term at every exit site; without a
/// budget, nested blocks/ifs inside a loop multiply copies level by level
/// (one 805-instruction PureDOOM function grew to ~9M term nodes), which
/// also makes lowering take minutes. Once the budget is spent, exits fall
/// back to let-bound `Var` continuations: semantically identical, just not
/// recognized as tight `FuncKind::Loop` backedges by `ir.rs`.
const INLINE_BUDGET_PER_FN: usize = 131_072;
const INLINE_MAX_REST_NODES: usize = 1024;

struct Compiler<'m> {
    m: &'m Module,
    names: Names,
    mem_bytes: usize,
    globals_base: i64,
    sp_cell: i64,
    pack_self: String,
    nfuncs: usize,
    inline_budget: usize,
    // per-function state
    frame_var: String,
    local_offsets: Vec<i64>,
    local_tys: Vec<Ty>,
    ret_exit: Option<Exit>,
    dropped_data: Vec<bool>,
    global_values: Vec<i64>,
}

fn err_link(msg: impl Into<String>) -> LowerError {
    LowerError::Link(msg.into())
}

impl<'m> Compiler<'m> {
    fn block_sig(&self, ty: &BlockTy) -> Result<(usize, usize)> {
        Ok(match ty {
            BlockTy::Empty => (0, 0),
            BlockTy::Val(_) => (0, 1),
            BlockTy::Func(i) => {
                let ft = self
                    .m
                    .types
                    .get(*i as usize)
                    .ok_or_else(|| err_link(format!("block type index {i} out of range")))?;
                (ft.params.len(), ft.results.len())
            }
        })
    }

    fn apply_exit(&self, exit: &Exit, stack: &[Term]) -> Term {
        let ar = exit.arity();
        if stack.len() < ar {
            return Term::Error;
        }
        let vals = &stack[stack.len() - ar..];
        exit.apply(vals)
    }

    fn label_apply(&self, labels: &[Label], depth: u32, stack: &[Term]) -> Term {
        let Some(label) = labels.len().checked_sub(1 + depth as usize).map(|i| &labels[i]) else {
            return Term::Error;
        };
        let exit = label.to_exit();
        self.apply_exit(&exit, stack)
    }

    fn mentions_loop_self(&self, labels: &[Label], t: &Term) -> bool {
        labels
            .iter()
            .filter_map(|l| l.loop_self())
            .any(|s| mentions(t, s))
    }

    /// Decide whether `rest` may be inlined as an exit term and, if so,
    /// charge `copies * nodes(rest)` against the per-function budget.
    /// `copies` is the number of exit applications in the bodies
    /// (fallthroughs plus branches targeting this label).
    fn reserve_inline(&mut self, labels: &[Label], rest: &Term, copies: usize) -> bool {
        let nodes = term_nodes_capped(rest, INLINE_MAX_REST_NODES + 1);
        if nodes > INLINE_MAX_REST_NODES {
            return false;
        }
        let cost = copies.saturating_mul(nodes);
        if cost > self.inline_budget {
            return false;
        }
        if !self.mentions_loop_self(labels, rest) {
            return false;
        }
        self.inline_budget -= cost;
        true
    }

    /// Balanced extraction of function `idx` from a pack rooted at
    /// `base` (a term evaluating to the pack tree).
    fn extract_from(&mut self, base: Term, idx: u32) -> Term {
        fn rec(c: &mut Compiler<'_>, scrut: Term, lo: usize, hi: usize, idx: usize) -> Term {
            if hi - lo <= 1 {
                return scrut;
            }
            let mid = (lo + hi) / 2;
            let l = c.names.fresh();
            let r = c.names.fresh();
            let taken = if idx < mid {
                rec(c, var(&l), lo, mid, idx)
            } else {
                rec(c, var(&r), mid, hi, idx)
            };
            Term::Case {
                scrutinee: Box::new(scrut),
                branches: vec![lam(&l, lam(&r, taken))],
            }
        }
        rec(self, base, 0, self.nfuncs, idx as usize)
    }

    fn extract_fn(&mut self, f: u32) -> Term {
        let base = app(var(&self.pack_self.clone()), var(&self.pack_self.clone()));
        self.extract_from(base, f)
    }

    /// Balanced pack tree over owned leaf terms (moved, not cloned:
    /// deep-cloning every function term here cost ~0.6 s on PureDOOM).
    fn pack_tree(terms: Vec<Term>) -> Term {
        fn rec(mut terms: Vec<Term>) -> Term {
            if terms.len() <= 1 {
                return terms.pop().expect("pack_tree non-empty range");
            }
            let mid = terms.len() / 2;
            let right = terms.split_off(mid);
            Term::Constr {
                tag: 0,
                fields: vec![rec(terms), rec(right)],
            }
        }
        rec(terms)
    }

    fn pop_n(&self, stack: &mut Vec<Term>, n: usize) -> Result<Vec<Term>> {
        if stack.len() < n {
            return Err(err_link("value stack underflow during lowering"));
        }
        Ok(stack.split_off(stack.len() - n))
    }

    fn pop1(&self, stack: &mut Vec<Term>) -> Result<Term> {
        Ok(self.pop_n(stack, 1)?[0].clone())
    }

    /// Push `t` (freezing it into a let-variable unless pure) and compile
    /// the rest of the sequence.
    fn push_and_seq(
        &mut self,
        t: Term,
        rest: &[Instr],
        labels: &[Label],
        mut stack: Vec<Term>,
        exit: &Exit,
    ) -> Result<Term> {
        if pure_safe(&t) {
            stack.push(t);
            return self.seq(rest, labels, stack, exit);
        }
        let v = self.names.fresh();
        stack.push(var(&v));
        let rest_term = self.seq(rest, labels, stack, exit)?;
        Ok(app(lam(&v, rest_term), t))
    }

    /// Sequence an effect before the rest of the sequence.
    fn effect_and_seq(
        &mut self,
        eff: Term,
        rest: &[Instr],
        labels: &[Label],
        stack: Vec<Term>,
        exit: &Exit,
    ) -> Result<Term> {
        let rest_term = self.seq(rest, labels, stack, exit)?;
        Ok(seq(&mut self.names, vec![eff], rest_term))
    }



    /// Compile a sequence. `exit` receives fallthrough stack values.
    fn seq(
        &mut self,
        instrs: &[Instr],
        labels: &[Label],
        stack: Vec<Term>,
        exit: &Exit,
    ) -> Result<Term> {
        let Some((first, rest)) = instrs.split_first() else {
            return Ok(self.apply_exit(exit, &stack));
        };
        match first {
            Instr::Block { ty, body } => {
                let (np, nr) = self.block_sig(ty)?;
                let mut rest_stack = stack.clone();
                self.pop_n(&mut rest_stack, np)?;
                let rvars: Vec<String> = (0..nr).map(|_| self.names.fresh()).collect();
                for v in &rvars {
                    rest_stack.push(var(v));
                }
                let rest_term = self.seq(rest, labels, rest_stack, exit)?;
                let copies = count_exit_applies(body, 1);
                let use_inline = self.reserve_inline(labels, &rest_term, copies);
                let block_exit = if use_inline {
                    Exit::Inline {
                        params: rvars.clone(),
                        term: Rc::new(rest_term.clone()),
                    }
                } else {
                    Exit::Var {
                        name: self.names.fresh(),
                        arity: nr,
                    }
                };
                let kont_var = match &block_exit {
                    Exit::Var { name, .. } => Some(name.clone()),
                    _ => None,
                };
                let mut body_labels = labels.to_vec();
                body_labels.push(Label::Block(block_exit.clone()));
                let body_term = self.seq(body, &body_labels, stack, &block_exit)?;
                Ok(match kont_var {
                    Some(kv) => {
                        let kont_lam = if rvars.is_empty() {
                            let d = self.names.fresh();
                            lam(&d, rest_term)
                        } else {
                            lam_chain(&rvars, rest_term)
                        };
                        app(lam(&kv, body_term), kont_lam)
                    }
                    None => body_term,
                })
            }
            Instr::Loop { ty, body } => {
                let (np, nr) = self.block_sig(ty)?;
                // Carried values are the loop *params* (branch arity);
                // fallthrough *results* are independent (e.g. a
                // 0-param loop yielding one value on exit).
                let carried = np;
                let packed = carried > 16;
                let arity = if packed { 1 } else { carried.max(1) };
                let self_var = self.names.fresh();
                let arg_vars: Vec<String> = (0..arity).map(|_| self.names.fresh()).collect();
                let mut base_stack = stack.clone();
                let inits = self.pop_n(&mut base_stack, carried)?;
                // Fallthrough (completing an iteration without branching
                // to the header) exits the loop into the following
                // sequence; only an explicit branch to the loop label
                // continues. Compile the rest first and use it as the
                // fallthrough exit, mirroring `Block` below/above.
                let rvars: Vec<String> = (0..nr).map(|_| self.names.fresh()).collect();
                let mut rest_stack = base_stack.clone();
                for v in &rvars {
                    rest_stack.push(var(v));
                }
                let rest_term = self.seq(rest, labels, rest_stack, exit)?;
                let use_inline = self.reserve_inline(labels, &rest_term, 1);
                let loop_exit = if use_inline {
                    Exit::Inline {
                        params: rvars.clone(),
                        term: Rc::new(rest_term.clone()),
                    }
                } else {
                    Exit::Var {
                        name: self.names.fresh(),
                        arity: nr,
                    }
                };
                let kont_var = match &loop_exit {
                    Exit::Var { name, .. } => Some(name.clone()),
                    _ => None,
                };
                let mut body_labels = labels.to_vec();
                body_labels.push(Label::Loop {
                    self_var: self_var.clone(),
                    carried,
                    packed,
                });
                let (body_stack, destructure) = if packed {
                    let vvars: Vec<String> =
                        (0..carried).map(|_| self.names.fresh()).collect();
                    let mut bs = base_stack.clone();
                    for v in &vvars {
                        bs.push(var(v));
                    }
                    (bs, Some(vvars))
                } else {
                    let mut bs = base_stack.clone();
                    for v in arg_vars.iter().take(carried) {
                        bs.push(var(v));
                    }
                    (bs, None)
                };
                let inner = self.seq(body, &body_labels, body_stack, &loop_exit)?;
                let body_term = match destructure {
                    Some(vvars) => Term::Case {
                        scrutinee: Box::new(var(&arg_vars[0])),
                        branches: vec![lam_chain(&vvars, inner)],
                    },
                    None => inner,
                };
                let m_term = lam(&self_var, lam_chain(&arg_vars, body_term));
                let s2 = self.names.fresh();
                let comb = lam(&s2, app(var(&s2), var(&s2)));
                let init_args: Vec<Term> = if packed {
                    vec![Term::Constr {
                        tag: 0,
                        fields: inits,
                    }]
                } else if carried == 0 {
                    vec![unit()]
                } else {
                    inits
                };
                let loop_term = apps(app(comb, m_term), init_args);
                Ok(match kont_var {
                    Some(kv) => {
                        let kont_lam = if rvars.is_empty() {
                            let d = self.names.fresh();
                            lam(&d, rest_term)
                        } else {
                            lam_chain(&rvars, rest_term)
                        };
                        app(lam(&kv, loop_term), kont_lam)
                    }
                    None => loop_term,
                })
            }
            Instr::If { ty, then, els } => {
                let (np, nr) = self.block_sig(ty)?;
                let mut stack2 = stack.clone();
                let cond = self.pop1(&mut stack2)?;
                let mut rest_stack = stack2.clone();
                self.pop_n(&mut rest_stack, np)?;
                let rvars: Vec<String> = (0..nr).map(|_| self.names.fresh()).collect();
                for v in &rvars {
                    rest_stack.push(var(v));
                }
                let rest_term = self.seq(rest, labels, rest_stack, exit)?;
                let copies =
                    count_exit_applies(then, 1) + count_exit_applies(els, 1);
                let use_inline = self.reserve_inline(labels, &rest_term, copies);
                let (if_exit, rest_term) = if use_inline {
                    (
                        Exit::Inline {
                            params: rvars.clone(),
                            term: Rc::new(rest_term.clone()),
                        },
                        rest_term,
                    )
                } else {
                    (Exit::Var {
                        name: self.names.fresh(),
                        arity: nr,
                    }, rest_term)
                };
                let kont_var = match &if_exit {
                    Exit::Var { name, .. } => Some(name.clone()),
                    _ => None,
                };
                let mut body_labels = labels.to_vec();
                body_labels.push(Label::Block(if_exit.clone()));
                let then_term = self.seq(then, &body_labels, stack2.clone(), &if_exit)?;
                let else_term = if els.is_empty() {
                    self.apply_exit(&if_exit, &stack2)
                } else {
                    self.seq(els, &body_labels, stack2, &if_exit)?
                };
                let core = ifte(
                    b2(Builtin::EqualsInteger, cond, int(0)),
                    else_term,
                    then_term,
                );
                Ok(match kont_var {
                    Some(kv) => {
                        let kont_lam = if rvars.is_empty() {
                            let d = self.names.fresh();
                            lam(&d, rest_term)
                        } else {
                            lam_chain(&rvars, rest_term)
                        };
                        app(lam(&kv, core), kont_lam)
                    }
                    None => core,
                })
            }
            Instr::Op(op) => self.op(op.clone(), rest, labels, stack, exit),
        }
    }
}

impl<'m> Compiler<'m> {
    fn check_mem(&self, mem: u32) -> Result<()> {
        if mem != 0 {
            return Err(LowerError::Unsupported(format!(
                "multi-memory (memory index {mem})"
            )));
        }
        Ok(())
    }

    fn addr_term(&self, base: Term, arg: &MemArg) -> Term {
        let u = u32_of(base);
        if arg.offset == 0 {
            u
        } else {
            add(u, bigint(BigInt::from(arg.offset)))
        }
    }

    fn load_term(&self, kind: LoadKind, addr: Term) -> Term {
        use Builtin::*;
        match kind {
            LoadKind::I32 => b1(MemLoadI32, addr),
            LoadKind::I64 => b1(MemLoadI64, addr),
            LoadKind::I32Load8S => b1(MemLoadI8, addr),
            LoadKind::I32Load8U => b1(MemLoadU8, addr),
            LoadKind::I32Load16S => b1(MemLoadI16, addr),
            LoadKind::I32Load16U => b1(MemLoadU16, addr),
            LoadKind::I64Load8S => b1(MemLoadI8, addr),
            LoadKind::I64Load8U => b1(MemLoadU8, addr),
            LoadKind::I64Load16S => b1(MemLoadI16, addr),
            LoadKind::I64Load16U => b1(MemLoadU16, addr),
            LoadKind::I64Load32S => b1(MemLoadI32, addr),
            LoadKind::I64Load32U => b1(MemLoadU32, addr),
            LoadKind::F32 => b1(MemLoadU32, addr),
            LoadKind::F64 => b1(MemLoadI64, addr),
        }
    }

    fn store_term(&self, kind: StoreKind, addr: Term, val: Term) -> Term {
        use Builtin::*;
        match kind {
            StoreKind::I32 | StoreKind::F32 => b2(MemStore32, addr, val),
            StoreKind::I64 | StoreKind::F64 => b2(MemStore64, addr, val),
            StoreKind::I32Store8 | StoreKind::I64Store8 => b2(MemStore8, addr, val),
            StoreKind::I32Store16 | StoreKind::I64Store16 => b2(MemStore16, addr, val),
            StoreKind::I64Store32 => b2(MemStore32, addr, val),
        }
    }

    fn slot_load(&self, ty: Ty, addr: Term) -> Term {
        use Builtin::*;
        match ty {
            Ty::I32 => b1(MemLoadI32, addr),
            Ty::I64 | Ty::F64 => b1(MemLoadI64, addr),
            Ty::F32 => b1(MemLoadU32, addr),
        }
    }

    fn slot_store(&self, ty: Ty, addr: Term, val: Term) -> Term {
        use Builtin::*;
        match ty {
            Ty::I32 | Ty::F32 => b2(MemStore32, addr, val),
            Ty::I64 | Ty::F64 => b2(MemStore64, addr, val),
        }
    }

    fn frame_slot_addr(&self, idx: u32) -> Result<Term> {
        let off = self
            .local_offsets
            .get(idx as usize)
            .ok_or_else(|| err_link(format!("local index {idx} out of range")))?;
        Ok(add(var(&self.frame_var.clone()), int(*off)))
    }

    fn global_slot_addr(&self, idx: u32) -> Term {
        int(self.globals_base + 8 * idx as i64)
    }

    fn extract_case(&mut self, scrut: Term, idx: usize, arity: usize) -> Term {
        let rvars: Vec<String> = (0..arity).map(|_| self.names.fresh()).collect();
        let body = var(&rvars[idx]);
        Term::Case {
            scrutinee: Box::new(scrut),
            branches: vec![lam_chain(&rvars, body)],
        }
    }

    fn call_results(
        &mut self,
        call: Term,
        results: usize,
        rest: &[Instr],
        labels: &[Label],
        mut stack: Vec<Term>,
        exit: &Exit,
    ) -> Result<Term> {
        match results {
            0 => self.effect_and_seq(call, rest, labels, stack, exit),
            1 => self.push_and_seq(call, rest, labels, stack, exit),
            n => {
                let pv = self.names.fresh();
                for i in 0..n {
                    let t = self.extract_case(var(&pv), i, n);
                    stack.push(t);
                }
                let rest_term = self.seq(rest, labels, stack, exit)?;
                Ok(app(lam(&pv, rest_term), call))
            }
        }
    }

    fn br_table_rec(
        &mut self,
        targets: &[u32],
        default: u32,
        idx: &Term,
        labels: &[Label],
        args: &[Term],
    ) -> Term {
        if targets.is_empty() {
            return self.label_apply_vals(labels, default, args);
        }
        if targets.len() == 1 {
            return ifte(
                lt_int(idx.clone(), int(1)),
                self.label_apply_vals(labels, targets[0], args),
                self.label_apply_vals(labels, default, args),
            );
        }
        let mid = targets.len() / 2;
        let idx2 = sub(idx.clone(), int(mid as i64));
        ifte(
            lt_int(idx.clone(), int(mid as i64)),
            self.br_table_rec(&targets[..mid], default, idx, labels, args),
            self.br_table_rec(&targets[mid..], default, &idx2, labels, args),
        )
    }

    fn label_apply_vals(&self, labels: &[Label], depth: u32, vals: &[Term]) -> Term {
        let Some(label) = labels.len().checked_sub(1 + depth as usize).map(|i| &labels[i]) else {
            return Term::Error;
        };
        label.to_exit().apply(vals)
    }

    fn table_entries(&self, table: u32, globals: &[i64]) -> Result<Vec<Option<u32>>> {
        let t = self
            .m
            .tables
            .get(table as usize)
            .ok_or_else(|| err_link(format!("table {table} out of range")))?;
        let size = usize::try_from(t.initial)
            .map_err(|_| err_link("table too large"))?;
        if size > 1_000_000 {
            return Err(LowerError::Unsupported(format!(
                "table size {size} too large for dispatch tree"
            )));
        }
        let mut entries = vec![None; size];
        for seg in &self.m.elems {
            if !seg.active || seg.table != table {
                continue;
            }
            let off = const_eval(&seg.offset_ops, globals)? as usize;
            for (i, f) in seg.funcs.iter().enumerate() {
                let Some(slot) = entries.get_mut(off + i) else {
                    return Err(err_link("element segment overflows table"));
                };
                *slot = Some(*f);
            }
        }
        Ok(entries)
    }

    fn dispatch_rec(
        &mut self,
        entries: &[Option<u32>],
        lo: usize,
        ty_idx: u32,
        idx: &Term,
        args: &[Term],
    ) -> Term {
        let expected = &self.m.types[ty_idx as usize];
        let usable = |e: &Option<u32>| -> bool {
            e.map_or(false, |f| {
                self.m.func_type(f).is_ok_and(|t| t == expected)
            })
        };
        if entries.iter().all(|e| !usable(e)) {
            return Term::Error;
        }
        if entries.len() == 1 {
            return match entries[0] {
                Some(f) if usable(&Some(f)) => {
                    let callee = self.extract_fn(f);
                    let mut call_args = args.to_vec();
                    if expected.params.is_empty() {
                        call_args.push(unit());
                    }
                    apps(callee, call_args)
                }
                _ => Term::Error,
            };
        }
        let mid = entries.len() / 2;
        let split = (lo + mid) as i64;
        ifte(
            lt_int(idx.clone(), int(split)),
            self.dispatch_rec(&entries[..mid], lo, ty_idx, idx, args),
            self.dispatch_rec(&entries[mid..], lo + mid, ty_idx, idx, args),
        )
    }
}

/// Count applications of the innermost enclosing label's exit in
/// `instrs`: `fallthroughs` fallthrough sites plus `br`/`br_if`/
/// `br_table` instructions whose target depth resolves to that label.
/// Nested constructs raise the depth that targets it.
fn count_exit_applies(instrs: &[Instr], fallthroughs: usize) -> usize {
    fn walk(instrs: &[Instr], depth: u32, count: &mut usize) {
        for instr in instrs {
            match instr {
                Instr::Op(op) => match op {
                    Op::Br(d) | Op::BrIf(d) => {
                        if *d == depth {
                            *count += 1;
                        }
                    }
                    Op::BrTable { targets, default } => {
                        *count += targets.iter().filter(|t| **t == depth).count();
                        if *default == depth {
                            *count += 1;
                        }
                    }
                    _ => {}
                },
                Instr::Block { body, .. } | Instr::Loop { body, .. } => {
                    walk(body, depth + 1, count)
                }
                Instr::If { then, els, .. } => {
                    walk(then, depth + 1, count);
                    walk(els, depth + 1, count);
                }
            }
        }
    }
    let mut count = fallthroughs;
    walk(instrs, 0, &mut count);
    count
}

/// Node count with early stop (used to bound inline duplication).
fn term_nodes_capped(t: &Term, cap: usize) -> usize {
    fn go(t: &Term, budget: &mut usize) -> usize {
        if *budget == 0 {
            return 0;
        }
        *budget -= 1;
        let mut n = 1usize;
        match t {
            Term::Delay(i) | Term::Force(i) => n += go(i, budget),
            Term::Lam { body, .. } => n += go(body, budget),
            Term::Apply(f, a) => {
                n += go(f, budget);
                n += go(a, budget);
            }
            Term::Constr { fields, .. } => {
                for f in fields {
                    n += go(f, budget);
                }
            }
            Term::Case { scrutinee, branches } => {
                n += go(scrutinee, budget);
                for b in branches {
                    n += go(b, budget);
                }
            }
            _ => {}
        }
        n
    }
    let mut budget = cap;
    go(t, &mut budget)
}

fn lam_chain(params: &[String], body: Term) -> Term {
    params.iter().rev().fold(body, |acc, p| lam(p, acc))
}

/// Evaluate a constant expression into an i64 (offsets and global
/// initializers). `globals` holds already-initialized values.
pub fn const_eval(ops: &[Op], globals: &[i64]) -> Result<i64> {
    let mut stack: Vec<i64> = Vec::new();
    for op in ops {
        match op {
            Op::I32Const(v) => stack.push(*v as i64),
            Op::I64Const(v) => stack.push(*v),
            Op::F32Const(b) => stack.push(*b as i64),
            Op::F64Const(b) => stack.push(*b as i64),
            Op::GlobalGet(g) => {
                let v = globals
                    .get(*g as usize)
                    .copied()
                    .ok_or_else(|| err_link(format!("global {g} in const expr")))?;
                stack.push(v)
            }
            Op::I32Add | Op::I64Add => {
                let b = stack.pop().ok_or_else(|| err_link("const stack"))?;
                let a = stack.pop().ok_or_else(|| err_link("const stack"))?;
                stack.push(a.wrapping_add(b));
            }
            Op::I32Sub | Op::I64Sub => {
                let b = stack.pop().ok_or_else(|| err_link("const stack"))?;
                let a = stack.pop().ok_or_else(|| err_link("const stack"))?;
                stack.push(a.wrapping_sub(b));
            }
            Op::I32Mul | Op::I64Mul => {
                let b = stack.pop().ok_or_else(|| err_link("const stack"))?;
                let a = stack.pop().ok_or_else(|| err_link("const stack"))?;
                stack.push(a.wrapping_mul(b));
            }
            other => {
                return Err(LowerError::Unsupported(format!(
                    "const-expr operator {other:?}"
                )))
            }
        }
    }
    stack
        .pop()
        .ok_or_else(|| err_link("empty const expression"))
}

impl<'m> Compiler<'m> {
    /// Compile one plain operator with the rest of its sequence.
    fn op(
        &mut self,
        op: Op,
        rest: &[Instr],
        labels: &[Label],
        mut stack: Vec<Term>,
        exit: &Exit,
    ) -> Result<Term> {
        match op {
            Op::Unreachable => Ok(Term::Error),
            Op::Nop => self.seq(rest, labels, stack, exit),
            Op::Block(_) | Op::Loop(_) | Op::If(_) | Op::Else | Op::End => {
                Err(err_link("unbalanced structured operator reached op()"))
            }
            Op::Br(depth) => Ok(self.label_apply(labels, depth, &stack)),
            Op::Return => {
                let ret = self
                    .ret_exit
                    .clone()
                    .ok_or_else(|| err_link("return outside function"))?;
                Ok(self.apply_exit(&ret, &stack))
            }
            Op::BrIf(depth) => {
                let cond = self.pop1(&mut stack)?;
                let taken = self.label_apply(labels, depth, &stack);
                let fall = self.seq(rest, labels, stack, exit)?;
                Ok(ifte(
                    b2(Builtin::EqualsInteger, cond, int(0)),
                    fall,
                    taken,
                ))
            }
            Op::BrTable { targets, default } => {
                let idx = self.pop1(&mut stack)?;
                let idx_u = u32_of(idx);
                let label = labels
                    .len()
                    .checked_sub(1 + default as usize)
                    .and_then(|i| labels.get(i))
                    .ok_or_else(|| err_link("br_table default depth out of range"))?;
                let ar = label.arity();
                let args = if ar == 0 {
                    Vec::new()
                } else {
                    stack[stack.len() - ar..].to_vec()
                };
                Ok(self.br_table_rec(&targets, default, &idx_u, labels, &args))
            }
            Op::Call(f) => {
                let ty = self.m.func_type(f)?.clone();
                let mut args = self.pop_n(&mut stack, ty.params.len())?;
                if ty.params.is_empty() {
                    // Zero-parameter callees are dummy-arg closures (see
                    // `compile_function`); apply them to `unit()`.
                    args.push(unit());
                }
                let callee = self.extract_fn(f);
                let call = apps(callee, args);
                self.call_results(call, ty.results.len(), rest, labels, stack, exit)
            }
            Op::CallIndirect { ty, table } => {
                self.check_mem(0)?;
                let fty = self
                    .m
                    .types
                    .get(ty as usize)
                    .cloned()
                    .ok_or_else(|| err_link(format!("call_indirect type {ty} out of range")))?;
                let idx = self.pop1(&mut stack)?;
                let args = self.pop_n(&mut stack, fty.params.len())?;
                let entries = self.table_entries(table, &self.global_values.clone())?;
                let idx_u = u32_of(idx);
                let call = self.dispatch_rec(&entries, 0, ty, &idx_u, &args);
                self.call_results(call, fty.results.len(), rest, labels, stack, exit)
            }
            Op::Drop => {
                self.pop1(&mut stack)?;
                self.seq(rest, labels, stack, exit)
            }
            Op::Select => {
                let c = self.pop1(&mut stack)?;
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let t = ifte(b2(Builtin::EqualsInteger, c, int(0)), b, a);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::LocalGet(i) => {
                let ty = self
                    .local_tys
                    .get(i as usize)
                    .copied()
                    .ok_or_else(|| err_link(format!("local {i} out of range")))?;
                let addr = self.frame_slot_addr(i)?;
                let t = self.slot_load(ty, addr);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::LocalSet(i) => {
                let ty = self
                    .local_tys
                    .get(i as usize)
                    .copied()
                    .ok_or_else(|| err_link(format!("local {i} out of range")))?;
                let v = self.pop1(&mut stack)?;
                let addr = self.frame_slot_addr(i)?;
                let eff = self.slot_store(ty, addr, v);
                self.effect_and_seq(eff, rest, labels, stack, exit)
            }
            Op::LocalTee(i) => {
                let ty = self
                    .local_tys
                    .get(i as usize)
                    .copied()
                    .ok_or_else(|| err_link(format!("local {i} out of range")))?;
                let v = stack
                    .last()
                    .cloned()
                    .ok_or_else(|| err_link("local.tee on empty stack"))?;
                let addr = self.frame_slot_addr(i)?;
                let eff = self.slot_store(ty, addr, v);
                self.effect_and_seq(eff, rest, labels, stack, exit)
            }
            Op::GlobalGet(i) => {
                let g = self
                    .m
                    .globals
                    .get(i as usize)
                    .ok_or_else(|| err_link(format!("global {i} out of range")))?;
                let t = self.slot_load(g.ty, self.global_slot_addr(i));
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::GlobalSet(i) => {
                let g = self
                    .m
                    .globals
                    .get(i as usize)
                    .ok_or_else(|| err_link(format!("global {i} out of range")))?;
                if !g.mutable {
                    return Err(err_link(format!("global.set on immutable global {i}")));
                }
                let v = self.pop1(&mut stack)?;
                let eff = self.slot_store(g.ty, self.global_slot_addr(i), v);
                self.effect_and_seq(eff, rest, labels, stack, exit)
            }
            Op::Load { kind, arg } => {
                self.check_mem(arg.memory)?;
                let base = self.pop1(&mut stack)?;
                let addr = self.addr_term(base, &arg);
                let t = self.load_term(kind, addr);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::Store { kind, arg } => {
                self.check_mem(arg.memory)?;
                let val = self.pop1(&mut stack)?;
                let base = self.pop1(&mut stack)?;
                let addr = self.addr_term(base, &arg);
                let eff = self.store_term(kind, addr, val);
                self.effect_and_seq(eff, rest, labels, stack, exit)
            }
            Op::MemorySize(mem) => {
                self.check_mem(mem)?;
                let pages = (self.mem_bytes / 65536) as i64;
                self.push_and_seq(int(pages), rest, labels, stack, exit)
            }
            Op::MemoryGrow(mem) => {
                // Fixed-size runtime memory never grows: report failure.
                self.check_mem(mem)?;
                self.push_and_seq(int(-1), rest, labels, stack, exit)
            }
            Op::MemoryCopy { dst, src } => {
                self.check_mem(dst)?;
                self.check_mem(src)?;
                let len = self.pop1(&mut stack)?;
                let s = self.pop1(&mut stack)?;
                let d = self.pop1(&mut stack)?;
                let eff = b3(
                    Builtin::MemCopy,
                    u32_of(d),
                    u32_of(s),
                    u32_of(len),
                );
                self.effect_and_seq(eff, rest, labels, stack, exit)
            }
            Op::MemoryFill(mem) => {
                self.check_mem(mem)?;
                let len = self.pop1(&mut stack)?;
                let byte = self.pop1(&mut stack)?;
                let d = self.pop1(&mut stack)?;
                let eff = b3(Builtin::MemSet, u32_of(d), byte, u32_of(len));
                self.effect_and_seq(eff, rest, labels, stack, exit)
            }
            Op::MemoryInit { data, mem } => {
                self.check_mem(mem)?;
                let seg = self
                    .m
                    .datas
                    .get(data as usize)
                    .ok_or_else(|| err_link(format!("data segment {data} out of range")))?;
                let len = self.pop1(&mut stack)?;
                let src_off = self.pop1(&mut stack)?;
                let dst = self.pop1(&mut stack)?;
                let eff = if self
                    .dropped_data
                    .get(data as usize)
                    .copied()
                    .unwrap_or(false)
                {
                    Term::Error
                } else {
                    let bs = Term::Constant(Constant::ByteString(seg.data.clone()));
                    let slice = b3(
                        Builtin::SliceByteString,
                        bs,
                        u32_of(src_off.clone()),
                        add(u32_of(src_off), u32_of(len.clone())),
                    );
                    b2(Builtin::MemInit, u32_of(dst), slice)
                };
                self.effect_and_seq(eff, rest, labels, stack, exit)
            }
            Op::DataDrop(data) => {
                if (data as usize) < self.dropped_data.len() {
                    self.dropped_data[data as usize] = true;
                }
                self.seq(rest, labels, stack, exit)
            }
            Op::TableInit { .. } | Op::ElemDrop(_) | Op::TableCopy { .. } => Err(
                LowerError::Unsupported("table.init/elem.drop/table.copy".into()),
            ),
            Op::I32Const(v) => self.push_and_seq(int(v as i64), rest, labels, stack, exit),
            Op::I64Const(v) => self.push_and_seq(int(v), rest, labels, stack, exit),
            Op::F32Const(b) => {
                self.push_and_seq(int(b as i64), rest, labels, stack, exit)
            }
            Op::F64Const(b) => {
                self.push_and_seq(int(b as i64), rest, labels, stack, exit)
            }
            numeric => self.numeric_op(numeric, rest, labels, stack, exit),
        }
    }

    fn numeric_op(
        &mut self,
        op: Op,
        rest: &[Instr],
        labels: &[Label],
        mut stack: Vec<Term>,
        exit: &Exit,
    ) -> Result<Term> {
        use Builtin::*;
        // Unary/binary pop helpers inline below via macros-free closures:
        // (closures borrowing stack mutably are awkward; write it out.)
        match op {
            // ---- i32 test / comparisons ----
            Op::I32Eqz => {
                let a = self.pop1(&mut stack)?;
                let t = bool01(eq_int(a, int(0)));
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I32Eq | Op::I32Ne | Op::I32LtS | Op::I32GtS | Op::I32LeS | Op::I32GeS
            | Op::I32LtU | Op::I32GtU | Op::I32LeU | Op::I32GeU => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let t = match op {
                    Op::I32Eq => bool01(eq_int(a, b)),
                    Op::I32Ne => ifte(eq_int(a, b), int(0), int(1)),
                    Op::I32LtS => bool01(lt_int(a, b)),
                    Op::I32GtS => bool01(lt_int(b, a)),
                    Op::I32LeS => bool01(le_int(a, b)),
                    Op::I32GeS => bool01(le_int(b, a)),
                    Op::I32LtU => cmp_u32("lt", a, b),
                    Op::I32GtU => cmp_u32("gt", a, b),
                    Op::I32LeU => cmp_u32("le", a, b),
                    Op::I32GeU => cmp_u32("ge", a, b),
                    _ => unreachable!(),
                };
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            // ---- i32 arithmetic ----
            Op::I32Add | Op::I32Sub | Op::I32Mul | Op::I32DivS | Op::I32DivU
            | Op::I32RemS | Op::I32RemU | Op::I32And | Op::I32Or | Op::I32Xor
            | Op::I32Shl | Op::I32ShrS | Op::I32ShrU => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let builtin = match op {
                    Op::I32Add => I32Add,
                    Op::I32Sub => I32Sub,
                    Op::I32Mul => I32Mul,
                    Op::I32DivS => I32DivS,
                    Op::I32DivU => I32DivU,
                    Op::I32RemS => I32RemS,
                    Op::I32RemU => I32RemU,
                    Op::I32And => I32And,
                    Op::I32Or => I32Or,
                    Op::I32Xor => I32Xor,
                    Op::I32Shl => I32Shl,
                    Op::I32ShrS => I32Sar,
                    Op::I32ShrU => I32ShrU,
                    _ => unreachable!(),
                };
                let t = b2(builtin, a, b);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I32Clz => {
                let a = self.pop1(&mut stack)?;
                let t = sub(int(31), floor_log2_u(&mut self.names, u32_of(a)));
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I32Ctz => {
                let a = self.pop1(&mut stack)?;
                let t = ctz_u(&mut self.names, u32_of(a), 32);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I32Popcnt => {
                let a = self.pop1(&mut stack)?;
                let t = popcnt_u(4, u32_of(a));
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I32Rotl => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let t = i32_rotl(a, b);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I32Rotr => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let t = i32_rotr(a, b);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I32Extend8S => {
                let a = self.pop1(&mut stack)?;
                let t = sign_extend(a, 8);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I32Extend16S => {
                let a = self.pop1(&mut stack)?;
                let t = sign_extend(a, 16);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I32WrapI64 => {
                let a = self.pop1(&mut stack)?;
                let t = wrap_i32(a);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            // ---- i64 test / comparisons ----
            Op::I64Eqz => {
                let a = self.pop1(&mut stack)?;
                let t = bool01(eq_int(a, int(0)));
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I64Eq | Op::I64Ne | Op::I64LtS | Op::I64GtS | Op::I64LeS | Op::I64GeS
            | Op::I64LtU | Op::I64GtU | Op::I64LeU | Op::I64GeU => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let t = match op {
                    Op::I64Eq => bool01(eq_int(a, b)),
                    Op::I64Ne => ifte(eq_int(a, b), int(0), int(1)),
                    Op::I64LtS => bool01(lt_int(a, b)),
                    Op::I64GtS => bool01(lt_int(b, a)),
                    Op::I64LeS => bool01(le_int(a, b)),
                    Op::I64GeS => bool01(le_int(b, a)),
                    Op::I64LtU => cmp_u64("lt", a, b),
                    Op::I64GtU => cmp_u64("gt", a, b),
                    Op::I64LeU => cmp_u64("le", a, b),
                    Op::I64GeU => cmp_u64("ge", a, b),
                    _ => unreachable!(),
                };
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            // ---- i64 arithmetic (emulated with wrapping) ----
            Op::I64Add | Op::I64Sub | Op::I64Mul | Op::I64DivS | Op::I64DivU
            | Op::I64RemS | Op::I64RemU => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let t = match op {
                    Op::I64Add => wrap_i64(add(a, b)),
                    Op::I64Sub => wrap_i64(sub(a, b)),
                    Op::I64Mul => wrap_i64(mul(a, b)),
                    // wasm traps on MIN/-1; wrapping here gives MIN.
                    // Division by zero still traps (QuotientInteger).
                    Op::I64DivS => wrap_i64(quot(a, b)),
                    Op::I64DivU => wrap_i64(div_floor(u64_of(a), u64_of(b))),
                    Op::I64RemS => rem_trunc(a, b),
                    Op::I64RemU => wrap_i64(mod_floor(u64_of(a), u64_of(b))),
                    _ => unreachable!(),
                };
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I64And | Op::I64Or | Op::I64Xor => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let t = match op {
                    Op::I64And => i64_and(a, b),
                    Op::I64Or => i64_or(a, b),
                    _ => i64_xor(a, b),
                };
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I64Shl | Op::I64ShrS | Op::I64ShrU | Op::I64Rotl | Op::I64Rotr => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let t = match op {
                    Op::I64Shl => i64_shl(a, b),
                    Op::I64ShrS => i64_shr_s(a, b),
                    Op::I64ShrU => i64_shr_u(a, b),
                    Op::I64Rotl => i64_rotl(a, b),
                    _ => i64_rotr(a, b),
                };
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I64Clz => {
                let a = self.pop1(&mut stack)?;
                let t = sub(int(63), floor_log2_u(&mut self.names, u64_of(a)));
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I64Ctz => {
                let a = self.pop1(&mut stack)?;
                let t = ctz_u(&mut self.names, u64_of(a), 64);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I64Popcnt => {
                let a = self.pop1(&mut stack)?;
                let t = popcnt_u(8, u64_of(a));
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I64ExtendI32S => {
                let a = self.pop1(&mut stack)?;
                self.push_and_seq(a, rest, labels, stack, exit)
            }
            Op::I64ExtendI32U => {
                let a = self.pop1(&mut stack)?;
                let t = u32_of(a);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I64Extend8S => {
                let a = self.pop1(&mut stack)?;
                let t = sign_extend(a, 8);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I64Extend16S => {
                let a = self.pop1(&mut stack)?;
                let t = sign_extend(a, 16);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I64Extend32S => {
                let a = self.pop1(&mut stack)?;
                let t = sign_extend(a, 32);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            other => self.float_op(other, rest, labels, stack, exit),
        }
    }

    fn float_op(
        &mut self,
        op: Op,
        rest: &[Instr],
        labels: &[Label],
        mut stack: Vec<Term>,
        exit: &Exit,
    ) -> Result<Term> {
        use Builtin::*;
        match op {
            Op::F32Add | Op::F32Sub | Op::F32Mul | Op::F32Div => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let builtin = match op {
                    Op::F32Add => F32Add,
                    Op::F32Sub => F32Sub,
                    Op::F32Mul => F32Mul,
                    _ => F32Div,
                };
                let t = b2(builtin, a, b);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::F64Add | Op::F64Sub | Op::F64Mul | Op::F64Div => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let builtin = match op {
                    Op::F64Add => F64Add,
                    Op::F64Sub => F64Sub,
                    Op::F64Mul => F64Mul,
                    _ => F64Div,
                };
                let t = b2(builtin, a, b);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::F32Abs | Op::F32Neg | Op::F64Abs | Op::F64Neg => {
                let a = self.pop1(&mut stack)?;
                let t = match op {
                    Op::F32Abs => f32_abs(a),
                    Op::F32Neg => f32_neg(a),
                    Op::F64Abs => f64_abs(a),
                    _ => f64_neg(a),
                };
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::F32Min | Op::F32Max | Op::F64Min | Op::F64Max => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let t = match op {
                    Op::F32Min => float_minmax(false, true, a, b),
                    Op::F32Max => float_minmax(false, false, a, b),
                    Op::F64Min => float_minmax(true, true, a, b),
                    _ => float_minmax(true, false, a, b),
                };
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::F32Copysign | Op::F64Copysign => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let t = if matches!(op, Op::F32Copysign) {
                    f32_copysign(a, b)
                } else {
                    f64_copysign(a, b)
                };
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::F32Eq | Op::F32Ne | Op::F32Lt | Op::F32Gt | Op::F32Le | Op::F32Ge
            | Op::F64Eq | Op::F64Ne | Op::F64Lt | Op::F64Gt | Op::F64Le | Op::F64Ge => {
                let b = self.pop1(&mut stack)?;
                let a = self.pop1(&mut stack)?;
                let (is64, cop) = match op {
                    Op::F32Eq => (false, "eq"),
                    Op::F32Ne => (false, "ne"),
                    Op::F32Lt => (false, "lt"),
                    Op::F32Gt => (false, "gt"),
                    Op::F32Le => (false, "le"),
                    Op::F32Ge => (false, "ge"),
                    Op::F64Eq => (true, "eq"),
                    Op::F64Ne => (true, "ne"),
                    Op::F64Lt => (true, "lt"),
                    Op::F64Gt => (true, "gt"),
                    Op::F64Le => (true, "le"),
                    _ => (true, "ge"),
                };
                let t = bool01(float_cmp(is64, cop, a, b));
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I32TruncF32S | Op::I32TruncF32U | Op::I32TruncF64S | Op::I32TruncF64U
            | Op::I64TruncF32S | Op::I64TruncF32U | Op::I64TruncF64S | Op::I64TruncF64U
            | Op::I32TruncSatF32S | Op::I32TruncSatF32U | Op::I32TruncSatF64S
            | Op::I32TruncSatF64U | Op::I64TruncSatF32S | Op::I64TruncSatF32U
            | Op::I64TruncSatF64S | Op::I64TruncSatF64U => {
                let a = self.pop1(&mut stack)?;
                let (is64, signed, out32, sat) = match op {
                    Op::I32TruncF32S => (false, true, true, false),
                    Op::I32TruncF32U => (false, false, true, false),
                    Op::I32TruncF64S => (true, true, true, false),
                    Op::I32TruncF64U => (true, false, true, false),
                    Op::I64TruncF32S => (false, true, false, false),
                    Op::I64TruncF32U => (false, false, false, false),
                    Op::I64TruncF64S => (true, true, false, false),
                    Op::I64TruncF64U => (true, false, false, false),
                    Op::I32TruncSatF32S => (false, true, true, true),
                    Op::I32TruncSatF32U => (false, false, true, true),
                    Op::I32TruncSatF64S => (true, true, true, true),
                    Op::I32TruncSatF64U => (true, false, true, true),
                    Op::I64TruncSatF32S => (false, true, false, true),
                    Op::I64TruncSatF32U => (false, false, false, true),
                    Op::I64TruncSatF64S => (true, true, false, true),
                    _ => (true, false, false, true),
                };
                let t = float_to_int(
                    &mut self.names,
                    a,
                    is64,
                    signed,
                    sat,
                    if out32 { 32 } else { 64 },
                );
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::F32ConvertI32S | Op::F32ConvertI32U | Op::F32ConvertI64S
            | Op::F32ConvertI64U | Op::F64ConvertI32S | Op::F64ConvertI32U
            | Op::F64ConvertI64S | Op::F64ConvertI64U => {
                let a = self.pop1(&mut stack)?;
                let (signed, is_i32, mant) = match op {
                    Op::F32ConvertI32S => (true, true, 23),
                    Op::F32ConvertI32U => (false, true, 23),
                    Op::F32ConvertI64S => (true, false, 23),
                    Op::F32ConvertI64U => (false, false, 23),
                    Op::F64ConvertI32S => (true, true, 52),
                    Op::F64ConvertI32U => (false, true, 52),
                    Op::F64ConvertI64S => (true, false, 52),
                    _ => (false, false, 52),
                };
                let t = int_to_float_bits(&mut self.names, a, signed, is_i32, mant);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::F32DemoteF64 => {
                let a = self.pop1(&mut stack)?;
                let t = f64_demote_f32(&mut self.names, a);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::F64PromoteF32 => {
                let a = self.pop1(&mut stack)?;
                let t = f32_promote_f64(&mut self.names, a);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I32ReinterpretF32 => {
                let a = self.pop1(&mut stack)?;
                let t = wrap_i32(a);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::F32ReinterpretI32 => {
                let a = self.pop1(&mut stack)?;
                let t = u32_of(a);
                self.push_and_seq(t, rest, labels, stack, exit)
            }
            Op::I64ReinterpretF64 | Op::F64ReinterpretI64 => {
                let a = self.pop1(&mut stack)?;
                self.push_and_seq(a, rest, labels, stack, exit)
            }
            other => Err(LowerError::Unsupported(format!(
                "numeric operator {other:?}"
            ))),
        }
    }

    fn compile_function(&mut self, fidx: u32) -> Result<Term> {
        let ty: FuncTy = self.m.func_type(fidx)?.clone();
        let body_idx = (fidx as usize)
            .checked_sub(self.m.func_imports)
            .ok_or_else(|| err_link("imported function has no body"))?;
        let body = self
            .m
            .code
            .get(body_idx)
            .ok_or_else(|| err_link(format!("function {fidx} body missing")))?;
        let instrs: &[Instr] = &body.instrs;
        let mut local_tys = ty.params.clone();
        local_tys.extend(body.locals.iter().copied());
        // Frame layout: each local aligned to its slot size, 8-byte slots
        // for i64/f64/f32-repr, 4 for i32.
        let mut offsets = Vec::with_capacity(local_tys.len());
        let mut off: i64 = 0;
        for t in &local_tys {
            let align = t.slot_size() as i64;
            off = (off + align - 1) / align * align;
            offsets.push(off);
            off += t.slot_size() as i64;
        }
        let frame_size = (off + 7) / 8 * 8;
        self.local_tys = local_tys.clone();
        self.local_offsets = offsets.clone();
        self.dropped_data = vec![false; self.m.datas.len()];
        let param_vars: Vec<String> = ty.params.iter().map(|_| self.names.fresh()).collect();
        let sp_var = self.names.fresh();
        // Frame slots are addressed from the loaded shadow-SP variable.
        self.frame_var = sp_var.clone();
        let ret_var = self.names.fresh();
        let rvars: Vec<String> = ty.results.iter().map(|_| self.names.fresh()).collect();
        let ret_exit = Exit::Var {
            name: ret_var.clone(),
            arity: ty.results.len(),
        };
        self.ret_exit = Some(ret_exit.clone());
        self.inline_budget = INLINE_BUDGET_PER_FN;
        let body_term = self.seq(instrs, &[], Vec::new(), &ret_exit)?;
        self.ret_exit = None;
        // Entry effects: bump shadow SP, store params, zero locals.
        let mut effects: Vec<Term> = Vec::new();
        let sp_addr = int(self.sp_cell);
        effects.push(b2(
            Builtin::MemStore64,
            sp_addr.clone(),
            add(var(&sp_var), int(frame_size)),
        ));
        for (i, t) in local_tys.iter().enumerate() {
            let addr = add(var(&sp_var), int(offsets[i]));
            let val = if i < param_vars.len() {
                var(&param_vars[i])
            } else {
                int(0)
            };
            effects.push(self.slot_store(*t, addr, val));
        }
        // Return continuation: pop the frame, then pack results.
        let pack = match rvars.len() {
            0 => unit(),
            1 => var(&rvars[0]),
            _ => Term::Constr {
                tag: 0,
                fields: rvars.iter().map(|v| var(v)).collect(),
            },
        };
        let pop_eff = b2(Builtin::MemStore64, sp_addr, var(&sp_var));
        let ret_body = seq(&mut self.names, vec![pop_eff], pack);
        let ret_kont = if rvars.is_empty() {
            let d = self.names.fresh();
            lam(&d, ret_body)
        } else {
            lam_chain(&rvars, ret_body)
        };
        let with_ret = app(lam(&ret_var, seq(&mut self.names, effects, body_term)), ret_kont);
        let with_sp = app(
            lam(&sp_var, with_ret),
            b1(Builtin::MemLoadI64, int(self.sp_cell)),
        );
        // Zero-parameter functions still need a leading lambda (over a
        // dummy argument, supplied as `unit()` at call sites): without
        // it the body term is inlined into the pack tree and *executed*
        // while the pack is being built, re-entering the pack builder
        // through every extract/call in the body (infinite recursion).
        Ok(if param_vars.is_empty() {
            let d = self.names.fresh();
            lam(&d, with_sp)
        } else {
            lam_chain(&param_vars, with_sp)
        })
    }
}

/// Resolve named variables to De Bruijn indices in place.
fn resolve_debruijn<'a>(t: &'a mut Term, scope: &mut Vec<&'a str>) -> Result<()> {
    match t {
        Term::Var(n) => {
            let pos = scope
                .iter()
                .rposition(|s| **s == n.text)
                .ok_or_else(|| err_link(format!("unbound variable {}", n.text)))?;
            n.index = scope.len() - pos;
            Ok(())
        }
        Term::Lam { param, body } => {
            scope.push(param.as_str());
            let r = resolve_debruijn(body, scope);
            scope.pop();
            r
        }
        Term::Delay(i) | Term::Force(i) => resolve_debruijn(i, scope),
        Term::Apply(f, a) => {
            resolve_debruijn(f, scope)?;
            resolve_debruijn(a, scope)
        }
        Term::Constr { fields, .. } => {
            for f in fields {
                resolve_debruijn(f, scope)?;
            }
            Ok(())
        }
        Term::Case { scrutinee, branches } => {
            resolve_debruijn(scrutinee, scope)?;
            for b in branches {
                resolve_debruijn(b, scope)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Lower a parsed module to a top-level
/// `Constr 0 [init_fn, tick_fn, fb_info_fn, key_down?, key_up?, sound_ptr?,
/// init_net?, net_tick?]` program (the optional fields are present only
/// when the module exports `doom_guest_key_down` / `doom_guest_key_up` /
/// `doom_guest_sound_ptr` / `doom_guest_init_net` /
/// `doom_guest_net_tick`; absent slots in an extended entry are 0, and
/// the net slots 6/7 are emitted only when at least one net export
/// exists, so legacy entries keep their exact 3/6-field shapes).
///
/// Runs on a dedicated 64 MiB-stack thread: `seq` recurses over every
/// instruction in a sequence (PureDOOM's largest function has ~6.4k) and
/// the generated term's let/Apply chains are comparably deep, so the
/// recursive compiler, De Bruijn resolution, and term clone/drop glue
/// overflow the default 2 MiB test-thread stack on large guests.
pub fn lower_module(m: &Module, cfg: &LowerConfig) -> Result<Program> {
    const STACK_BYTES: usize = 64 * 1024 * 1024;
    std::thread::scope(|scope| {
        match std::thread::Builder::new()
            .stack_size(STACK_BYTES)
            .spawn_scoped(scope, || lower_module_inner(m, cfg))
        {
            Ok(handle) => match handle.join() {
                Ok(result) => result,
                Err(panic) => std::panic::resume_unwind(panic),
            },
            Err(e) => Err(err_link(format!("cannot spawn lowering thread: {e}"))),
        }
    })
}

fn lower_module_inner(m: &Module, cfg: &LowerConfig) -> Result<Program> {
    if m.memories.len() > 1 {
        return Err(LowerError::Unsupported("multi-memory modules".into()));
    }
    if m.memories.iter().any(|x| x.memory64) {
        return Err(LowerError::Unsupported("memory64 memories".into()));
    }
    let mem_bytes = cfg
        .mem_bytes
        .unwrap_or_else(|| m.declared_mem_bytes() as usize);
    let ng = m.globals.len() as i64;
    if (mem_bytes as i64) < 8192 + ng * 8 {
        return Err(err_link(format!(
            "linear memory {mem_bytes} too small for spill region"
        )));
    }
    let sp_cell = mem_bytes as i64 - 8;
    let globals_base = sp_cell - ng * 8;
    // Shadow-stack base: frames grow upward from here toward the
    // globals at the top of memory. Seeding the SP cell with this
    // base in `init_fn` keeps frames out of the guest's static data /
    // wasm stack at low addresses (a zero seed overwrites them).
    // Reserve a quarter of memory (capped at 16 MiB) for call depth.
    let shadow_reserve = ((mem_bytes / 4).min(16 * 1024 * 1024) / 8 * 8) as i64;
    let shadow_base = globals_base - shadow_reserve;
    // Global initial values (imports zero; defined evaluated in order).
    let mut global_values: Vec<i64> = Vec::with_capacity(m.globals.len());
    for g in &m.globals {
        if g.imported {
            global_values.push(0);
        } else {
            global_values.push(const_eval(&g.init_ops, &global_values)?);
        }
    }
    let mut c = Compiler {
        m,
        names: Names::new(),
        mem_bytes,
        globals_base,
        sp_cell,
        pack_self: String::new(),
        nfuncs: m.func_ty.len(),
        inline_budget: INLINE_BUDGET_PER_FN,
        frame_var: String::new(),
        local_offsets: Vec::new(),
        local_tys: Vec::new(),
        ret_exit: None,
        dropped_data: Vec::new(),
        global_values: global_values.clone(),
    };
    c.pack_self = c.names.fresh();
    // Compile all functions (imports become trapping stubs).
    let mut func_terms: Vec<Term> = Vec::with_capacity(c.nfuncs);
    let trace = std::env::var_os("WASM2UPLC_TRACE").is_some();
    for fidx in 0..c.nfuncs as u32 {
        if trace {
            eprintln!("wasm2uplc: compiling function {fidx}");
        }
        if (fidx as usize) < m.func_imports {
            let ty = m.func_type(fidx)?.clone();
            let pvars: Vec<String> = ty.params.iter().map(|_| c.names.fresh()).collect();
            // Same dummy-arg convention as `compile_function`: a
            // zero-parameter import stub must still be a closure.
            let stub = if pvars.is_empty() {
                let d = c.names.fresh();
                lam(&d, Term::Error)
            } else {
                lam_chain(&pvars, Term::Error)
            };
            func_terms.push(stub);
        } else {
            let t = c.compile_function(fidx)?;
            if trace {
                eprintln!(
                    "wasm2uplc: function {fidx} done ({} nodes)",
                    term_nodes_capped(&t, usize::MAX)
                );
            }
            func_terms.push(t);
        }
    }
    if func_terms.is_empty() {
        return Err(err_link("module declares no functions"));
    }
    let pack_fn = lam(&c.pack_self.clone(), Compiler::pack_tree(func_terms));
    let s2 = c.names.fresh();
    let comb = lam(&s2, app(var(&s2), var(&s2)));
    let pack_val = app(comb, pack_fn);
    let pack_var = c.names.fresh();

    // init_fn(Constr 0 [wad_ptr, wad_len])
    let init_fn = {
        let arg = c.names.fresh();
        let mut effects: Vec<Term> = Vec::new();
        // Seed the shadow SP before any guest code runs (see shadow_base).
        effects.push(b2(Builtin::MemStore64, int(sp_cell), int(shadow_base)));
        for (i, g) in m.globals.iter().enumerate() {
            effects.push(c.slot_store(
                g.ty,
                c.global_slot_addr(i as u32),
                int(global_values[i]),
            ));
        }
        for d in &m.datas {
            if !d.active {
                continue;
            }
            let off = const_eval(&d.offset_ops, &global_values)?;
            let mut at = off;
            for chunk in d.data.chunks(32768) {
                effects.push(b2(
                    Builtin::MemInit,
                    int(at),
                    Term::Constant(Constant::ByteString(chunk.to_vec())),
                ));
                at += chunk.len() as i64;
            }
        }
        let ptr_t = {
            let p = c.names.fresh();
            let l = c.names.fresh();
            Term::Case {
                scrutinee: Box::new(var(&arg)),
                branches: vec![lam(&p, lam(&l, var(&p)))],
            }
        };
        let len_t = {
            let p = c.names.fresh();
            let l = c.names.fresh();
            Term::Case {
                scrutinee: Box::new(var(&arg)),
                branches: vec![lam(&p, lam(&l, var(&l)))],
            }
        };
        let call = exported_call(&mut c, &pack_var, "doom_guest_init", vec![ptr_t, len_t])?;
        let tail = match call {
            Some(t) => seq(&mut c.names, vec![t], unit()),
            None => unit(),
        };
        lam(&arg, seq(&mut c.names, effects, tail))
    };

    // tick_fn(tic_num)
    let tick_fn = {
        let t = c.names.fresh();
        match exported_call(&mut c, &pack_var, "doom_guest_tick", vec![var(&t)])? {
            Some(call) => {
                // tick returns its single result (or unit for void guests).
                let fidx = m.export_func("doom_guest_tick").unwrap();
                let nr = m.func_type(fidx)?.results.len();
                let body = if nr == 0 {
                    seq(&mut c.names, vec![call], unit())
                } else {
                    call
                };
                lam(&t, body)
            }
            None => lam(&t, unit()),
        }
    };

    // fb_info_fn(unit) -> Constr 0 [fb_ptr(), gametic()]
    let fb_info_fn = {
        let u = c.names.fresh();
        let fb = exported_call(&mut c, &pack_var, "doom_guest_fb_ptr", vec![])
            .ok()
            .flatten()
            .unwrap_or_else(|| int(0));
        let gt = exported_call(&mut c, &pack_var, "doom_guest_gametic", vec![])
            .ok()
            .flatten()
            .unwrap_or_else(|| int(0));
        lam(
            &u,
            Term::Constr {
                tag: 0,
                fields: vec![fb, gt],
            },
        )
    };

    // Optional exports, in the fixed slots the WASM backend reads
    // after `[init, tick, fb_info]`: 3=key_down, 4=key_up, 5=sound_ptr.
    // A slot holds `int(0)` when the module does not export it (the
    // backend treats 0 as absent). Emitted only when at least one
    // optional export exists, so modules without them keep the
    // legacy 3-field entry shape.
    let key_down_fn = {
        let k = c.names.fresh();
        match exported_call(&mut c, &pack_var, "doom_guest_key_down", vec![var(&k)])? {
            Some(call) => Some(lam(&k, seq(&mut c.names, vec![call], unit()))),
            None => None,
        }
    };
    let key_up_fn = {
        let k = c.names.fresh();
        match exported_call(&mut c, &pack_var, "doom_guest_key_up", vec![var(&k)])? {
            Some(call) => Some(lam(&k, seq(&mut c.names, vec![call], unit()))),
            None => None,
        }
    };
    let sound_ptr_fn = {
        let u = c.names.fresh();
        match exported_call(&mut c, &pack_var, "doom_guest_sound_ptr", vec![])? {
            Some(call) => Some(lam(&u, call)),
            None => None,
        }
    };
    // Optional netplay exports, slots 6=init_net(wad_ptr, wad_len, cfg)
    // and 7=net_tick(tic, p0_cmd, p1_cmd) -> i32 state. init_net is a
    // standalone alternative to init_fn (void result, sequenced to
    // unit like key_down); net_tick returns its i32 result directly
    // (fixnum-encoded by the generic export call, like tick).
    let init_net_fn = {
        let p = c.names.fresh();
        let l = c.names.fresh();
        let g = c.names.fresh();
        match exported_call(
            &mut c,
            &pack_var,
            "doom_guest_init_net",
            vec![var(&p), var(&l), var(&g)],
        )? {
            Some(call) => {
                // init_net is a standalone alternative to init_fn, so
                // it must run the same seeding effects init_fn runs
                // (shadow SP, guest globals, active data segments)
                // before any guest code executes; without them the
                // guest runs on zeroed static data. Seeding is
                // idempotent and init_fn is left untouched.
                let mut effects: Vec<Term> = Vec::new();
                effects.push(b2(Builtin::MemStore64, int(sp_cell), int(shadow_base)));
                for (i, gl) in m.globals.iter().enumerate() {
                    effects.push(c.slot_store(
                        gl.ty,
                        c.global_slot_addr(i as u32),
                        int(global_values[i]),
                    ));
                }
                for d in &m.datas {
                    if !d.active {
                        continue;
                    }
                    let off = const_eval(&d.offset_ops, &global_values)?;
                    let mut at = off;
                    for chunk in d.data.chunks(32768) {
                        effects.push(b2(
                            Builtin::MemInit,
                            int(at),
                            Term::Constant(Constant::ByteString(chunk.to_vec())),
                        ));
                        at += chunk.len() as i64;
                    }
                }
                effects.push(call);
                Some(lam_chain(&[p, l, g], seq(&mut c.names, effects, unit())))
            }
            None => None,
        }
    };
    let net_tick_fn = {
        let t = c.names.fresh();
        let a = c.names.fresh();
        let b = c.names.fresh();
        match exported_call(
            &mut c,
            &pack_var,
            "doom_guest_net_tick",
            vec![var(&t), var(&a), var(&b)],
        )? {
            Some(call) => Some(lam_chain(&[t, a, b], call)),
            None => None,
        }
    };
    let mut fields = vec![init_fn, tick_fn, fb_info_fn];
    if key_down_fn.is_some()
        || key_up_fn.is_some()
        || sound_ptr_fn.is_some()
        || init_net_fn.is_some()
        || net_tick_fn.is_some()
    {
        fields.push(key_down_fn.unwrap_or_else(|| int(0)));
        fields.push(key_up_fn.unwrap_or_else(|| int(0)));
        fields.push(sound_ptr_fn.unwrap_or_else(|| int(0)));
        if init_net_fn.is_some() || net_tick_fn.is_some() {
            fields.push(init_net_fn.unwrap_or_else(|| int(0)));
            fields.push(net_tick_fn.unwrap_or_else(|| int(0)));
        }
    }

    let top = Term::Constr { tag: 0, fields };
    let mut term = app(lam(&pack_var, top), pack_val);
    resolve_debruijn(&mut term, &mut Vec::new())?;
    Ok(Program {
        version: Version(1, 1, 0),
        term,
    })
}

fn exported_call(
    c: &mut Compiler<'_>,
    pack_var: &str,
    name: &str,
    args: Vec<Term>,
) -> Result<Option<Term>> {
    let Some(f) = c.m.export_func(name) else {
        return Ok(None);
    };
    let _ = name;
    let callee = c.extract_from(var(pack_var), f);
    let mut args = args;
    if c.m.func_type(f)?.params.is_empty() {
        debug_assert!(args.is_empty(), "zero-parameter export takes no args");
        args.push(unit());
    }
    Ok(Some(apps(callee, args)))
}

