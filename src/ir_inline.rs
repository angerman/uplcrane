//! Single-use small-body `Case.direct` inlining support for the Cranelift
//! Tier-2 JIT.
//!
//! Every `DirectCaseTarget` is created fresh for exactly one `Case` branch,
//! so inlining its body into that branch's fast path never duplicates code:
//! the original `IrFunc` stays in the module (the arity-mismatch fallback
//! curry chain still calls it through `CallCaseTarget`). The JIT therefore
//! only needs a size/cleanliness guard, a nesting-depth guard, and a
//! per-caller growth budget — no call-site counting, no cycle risk from the
//! target graph itself (a `CaseTarget` body can never name itself).
//!
//! The transform is semantics-preserving by construction:
//! * argument evaluation order is unchanged (the scrutinee and its tag/arity
//!   checks still run first; field values are pure heap loads),
//! * callee `LocalId`s are remapped to fresh caller locals (no collision,
//!   including inside nested `Let`/`Loop`/`Case`/`MakeClosure`/`Delay`),
//! * `Env` slots resolve to the branch's own capture `VarRef`s,
//! * budget accounting is identical (the `2 * arity` step charge and flush
//!   that precede the direct call are emitted before the inlined body, and
//!   the body keeps its own internal charges).

use crate::ir::{FuncId, FuncKind, IrExpr, IrFunc, LocalId, VarRef};

/// Maximum body size (IR nodes) eligible for `Case.direct` inlining.
/// Covers >90% of case targets in practice while keeping hot dispatch
/// functions dense in L1i.
pub const MAX_INLINE_NODES: usize = 48;
/// Maximum nested `Case.direct` inline depth per emission path. The target
/// graph cannot cycle, so this only bounds pathological nesting depth.
pub const MAX_INLINE_DEPTH: usize = 6;
/// Maximum total inlined IR nodes per compiled function. Single-use targets
/// never duplicate globally, but one dispatch function with hundreds of
/// branches still needs a cap so it stays dense in L1i.
pub const MAX_INLINE_GROWTH: usize = 512;
/// Maximum body size (IR nodes) eligible for `MakeDelay` join flattening.
/// Covers the hot `if/else` join continuations while keeping pathological
/// delay chains (e.g. `doom.zflat`) from bloating any single function.
pub const MAX_JOIN_BODY_NODES: usize = 144;
/// Conservative per-function inlining growth cap for `MakeDelay` joins
/// outside loop functions, so cold branches stay lazily compiled.
pub const MAX_NONLOOP_INLINE_GROWTH: usize = 128;
/// Conservative per-delay body cap for `MakeDelay` joins outside loop
/// functions.
pub const MAX_NONLOOP_JOIN_BODY_NODES: usize = 32;

/// Outcome of scanning a candidate body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanOutcome {
    /// Small enough and free of constructs the inliner does not handle.
    Inline { nodes: usize },
    /// Too large (node count exceeded `cap`).
    TooLarge,
    /// Contains a construct that must stay outlined (currently only
    /// `LoopContinue`, which targets the lexically enclosing loop header).
    Unsupported,
}

/// Iteratively scan `e`, counting IR nodes up to `cap` and rejecting bodies
/// the direct inliner cannot handle. Never recurses (deep `Let` chains in
/// real programs would overflow the emission stack otherwise).
pub fn scan_body(e: &IrExpr, cap: usize) -> ScanOutcome {
    let mut nodes = 0usize;
    let mut stack = vec![e];
    while let Some(x) = stack.pop() {
        nodes += 1;
        if nodes > cap {
            return ScanOutcome::TooLarge;
        }
        match x {
            IrExpr::LoopContinue { .. } => return ScanOutcome::Unsupported,
            IrExpr::Let { rhs, body, .. } => {
                stack.push(rhs);
                stack.push(body);
            }
            IrExpr::AddSteps { inner, .. } => stack.push(inner),
            IrExpr::Apply { func, arg } => {
                stack.push(func);
                stack.push(arg);
            }
            IrExpr::Force { expr } => stack.push(expr),
            IrExpr::SaturatedBuiltin { args, .. } => {
                for a in args {
                    stack.push(a);
                }
            }
            IrExpr::IfThenElse {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                stack.push(cond);
                stack.push(then_branch);
                stack.push(else_branch);
            }
            IrExpr::ChooseList {
                list,
                nil_branch,
                cons_branch,
                ..
            } => {
                stack.push(list);
                stack.push(nil_branch);
                stack.push(cons_branch);
            }
            IrExpr::Constr { fields, .. } => {
                for f in fields {
                    stack.push(f);
                }
            }
            IrExpr::Case {
                scrutinee, branches,
            } => {
                stack.push(scrutinee);
                for b in branches {
                    stack.push(&b.fallback);
                }
            }
            IrExpr::InlineCase {
                scrutinee, branches,
            } => {
                stack.push(scrutinee);
                for b in branches {
                    stack.push(&b.body);
                    if let Some(f) = &b.fallback {
                        stack.push(f);
                    }
                }
            }
            IrExpr::CallLoop { args, .. } => {
                for a in args {
                    stack.push(a);
                }
            }
            _ => {}
        }
    }
    ScanOutcome::Inline { nodes }
}

/// Remapping for one inlined `CaseTarget` body: callee `LocalId` →
/// fresh caller local, callee `Env` slot → already-resolved caller `VarRef`.
/// `env_map` entries are resolved through any enclosing frames *before* the
/// frame is pushed, so they always name bottom-scope (real caller) slots.
/// `env_ranges` carries the matching caller-proven [`crate::iranges`]
/// fact per callee `Env` slot (parallel to `env_map`).
#[derive(Debug, Clone)]
pub struct InlineFrame {
    pub local_map: Vec<LocalId>,
    pub env_map: Vec<VarRef>,
    pub env_ranges: Vec<Option<crate::iranges::IntRange>>,
}

/// Eligibility of `target` for inlining into its single direct call site.
/// Pure IR check shared by emission and unit tests.
pub fn inline_eligible(target: &IrFunc) -> ScanOutcome {
    if !matches!(target.kind, FuncKind::CaseTarget(_)) {
        return ScanOutcome::Unsupported;
    }
    scan_body(&target.body, MAX_INLINE_NODES)
}

/// Resolve one capture `VarRef` (naming a slot in the *current* emission
/// scope) to the `VarRef` to store in the new frame. Pure helper so the
/// mapping rule is unit-testable without a Cranelift builder.
pub fn resolve_capture(
    capture: VarRef,
    outer_local_map: Option<&[LocalId]>,
    outer_env_map: Option<&[VarRef]>,
) -> VarRef {
    match capture {
        VarRef::Local(id) => VarRef::Local(
            outer_local_map
                .and_then(|m| m.get(id as usize).copied())
                .unwrap_or(id),
        ),
        VarRef::Env(slot) => outer_env_map
            .and_then(|m| m.get(slot as usize).copied())
            .unwrap_or(VarRef::Env(slot)),
    }
}

/// Look up the direct target of a call site. Returns `None` for unknown ids
/// so emission fails closed to the checked indirect call.
pub fn direct_target<'m>(
    module: &'m crate::ir::IrModule,
    func_id: FuncId,
) -> Option<&'m IrFunc> {
    module.functions.get(func_id as usize)
}

/// Maximum nesting depth for chained non-escaping `MakeDelay`s. Real
/// `if / else if / else` chains nest a handful deep; beyond this the check
/// fails closed to the heap-allocated `Delay` object.
pub const MAX_DELAY_NESTING: usize = 64;

/// Whether `Let local = MakeDelay(..) in body` may be lowered to a shared
/// Cranelift join block instead of a heap-allocated `DelayObj`.
///
/// Returns `true` iff every use of `Local(local)` in `body` is either
/// * a direct child `Force(Var(Local(local)))` in tail position (the `uplcc`
///   `ifcont` continuation pattern), or
/// * a capture of a nested `Let d2 = MakeDelay(captures ∋ local) in b2`
///   which is itself non-escaping in `b2` (chained `if / else if / else`).
///
/// Any other use — non-tail force, `MakeClosure`/`CallLoop`/`CallCaseTarget`/
/// `DirectCaseTarget` capture, builtin operand, case scrutinee, … — escapes
/// and forces the heap path. The walk is iterative (deep `Let` chains must
/// not recurse) and mirrors the JIT emitter's tail threading exactly:
/// `Let`/`AddSteps` bodies, `IfThenElse`/`ChooseList`/`InlineCase` branch
/// bodies inherit tailness; every other child position (including `Case`
/// fallbacks, which the emitter always evaluates non-tail) is non-tail.
/// Module-aware non-escaping check for `Let local = MakeDelay(..) in body`.
/// Unlike the standalone [`delay_is_non_escaping`], when `local` is captured
/// by a nested `Let d2 = MakeDelay(f2, caps) in b2`, this also verifies that
/// `f2` itself is join-eligible within the remaining depth budget and that
/// the captured `Env(slot)` inside `f2.body` is non-escaping too — so `d2`
/// can never fall back to the heap path and read an unbound join local.
///
/// `remaining_growth` is the node budget left for the whole dependent join
/// group (the caller seeds it with its per-function growth cap minus
/// already-reserved growth). Every nested dependent `MakeDelay` deducts its
/// target body size up front; the check fails closed when the entire group
/// does not fit, so a dependent approved here can never be rejected for
/// growth later. `max_body_nodes` caps each dependent target body (loop
/// functions use the larger cap; others use the conservative one).
pub fn delay_is_non_escaping_in_module(
    local: LocalId,
    body: &IrExpr,
    in_tail: bool,
    module: &crate::ir::IrModule,
    active_joins: &[FuncId],
    rem_depth: usize,
    remaining_growth: &mut usize,
    max_body_nodes: usize,
) -> bool {
    varref_is_non_escaping_in_module(
        VarRef::Local(local),
        body,
        in_tail,
        module,
        active_joins,
        rem_depth,
        0,
        remaining_growth,
        max_body_nodes,
    )
}

fn delay_target_join_eligible<'m>(
    module: &'m crate::ir::IrModule,
    func_id: FuncId,
    captures_len: usize,
    active_joins: &[FuncId],
    rem_depth: usize,
    max_body_nodes: usize,
) -> Option<(&'m IrFunc, usize)> {
    if rem_depth == 0 || active_joins.contains(&func_id) {
        return None;
    }
    let target = direct_target(module, func_id)?;
    if !matches!(target.kind, FuncKind::Delay) {
        return None;
    }
    if target.env_len as usize != captures_len {
        return None;
    }
    let ScanOutcome::Inline { nodes } = scan_body(&target.body, max_body_nodes)
    else {
        return None;
    };
    Some((target, nodes))
}

fn varref_is_non_escaping_in_module(
    target_var: VarRef,
    body: &IrExpr,
    in_tail: bool,
    module: &crate::ir::IrModule,
    active_joins: &[FuncId],
    rem_depth: usize,
    nesting: usize,
    remaining_growth: &mut usize,
    max_body_nodes: usize,
) -> bool {
    if nesting > MAX_DELAY_NESTING {
        return false;
    }
    let mut stack: Vec<(&IrExpr, bool)> = vec![(body, in_tail)];
    while let Some((node, tail)) = stack.pop() {
        match node {
            IrExpr::Var(v) if *v == target_var => return false,
            IrExpr::Force { expr } => {
                if let IrExpr::Var(v) = expr.as_ref() {
                    if *v == target_var {
                        if !tail {
                            return false;
                        }
                        continue;
                    }
                }
                stack.push((expr, false));
            }
            IrExpr::Let {
                local: d2,
                rhs,
                body: b2,
                ..
            } => {
                if VarRef::Local(*d2) == target_var {
                    return false;
                }
                if let IrExpr::MakeDelay { func_id, captures } = rhs.as_ref() {
                    if captures.contains(&target_var) {
                        // `d2` must itself be guaranteed to lower as a join
                        // point, and `target_var`'s capture slot(s) inside
                        // `f2.body` must also be non-escaping.
                        if !tail {
                            return false;
                        }
                        let Some((t2, nested_nodes)) = delay_target_join_eligible(
                            module,
                            *func_id,
                            captures.len(),
                            active_joins,
                            rem_depth,
                            max_body_nodes,
                        ) else {
                            return false;
                        };
                        // Reserve the dependent's join body up front: the
                        // whole group must fit in the remaining growth, so
                        // an approved dependent can never fail the growth
                        // cap when it later lowers.
                        if nested_nodes > *remaining_growth {
                            return false;
                        }
                        *remaining_growth -= nested_nodes;
                        let mut next_active = active_joins.to_vec();
                        next_active.push(*func_id);
                        for (slot, cap) in captures.iter().enumerate() {
                            if *cap == target_var
                                && !varref_is_non_escaping_in_module(
                                    VarRef::Env(slot as u32),
                                    &t2.body,
                                    true,
                                    module,
                                    &next_active,
                                    rem_depth - 1,
                                    nesting + 1,
                                    remaining_growth,
                                    max_body_nodes,
                                )
                            {
                                return false;
                            }
                        }
                        if !varref_is_non_escaping_in_module(
                            VarRef::Local(*d2),
                            b2,
                            tail,
                            module,
                            active_joins,
                            rem_depth - 1,
                            nesting + 1,
                            remaining_growth,
                            max_body_nodes,
                        ) {
                            return false;
                        }
                        stack.push((b2, tail));
                        continue;
                    }
                }
                stack.push((rhs, false));
                stack.push((b2, tail));
            }
            IrExpr::AddSteps { inner, .. } => stack.push((inner, tail)),
            IrExpr::Apply { func, arg } => {
                stack.push((func, false));
                stack.push((arg, false));
            }
            IrExpr::SaturatedBuiltin { args, .. } => {
                for a in args {
                    if matches!(a, IrExpr::Var(v) if *v == target_var) {
                        return false;
                    }
                    stack.push((a, false));
                }
            }
            IrExpr::IfThenElse {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                if matches!(cond.as_ref(), IrExpr::Var(v) if *v == target_var) {
                    return false;
                }
                stack.push((cond, false));
                stack.push((then_branch, tail));
                stack.push((else_branch, tail));
            }
            IrExpr::ChooseList {
                list,
                nil_branch,
                cons_branch,
                ..
            } => {
                if matches!(list.as_ref(), IrExpr::Var(v) if *v == target_var) {
                    return false;
                }
                stack.push((list, false));
                stack.push((nil_branch, tail));
                stack.push((cons_branch, tail));
            }
            IrExpr::Constr { fields, .. } => {
                for f in fields {
                    if matches!(f, IrExpr::Var(v) if *v == target_var) {
                        return false;
                    }
                    stack.push((f, false));
                }
            }
            IrExpr::Case {
                scrutinee,
                branches,
            } => {
                if matches!(scrutinee.as_ref(), IrExpr::Var(v) if *v == target_var) {
                    return false;
                }
                stack.push((scrutinee, false));
                for b in branches {
                    if let Some(direct) = &b.direct {
                        if direct.captures.contains(&target_var) {
                            return false;
                        }
                    }
                    stack.push((&b.fallback, false));
                }
            }
            IrExpr::InlineCase {
                scrutinee,
                branches,
            } => {
                if matches!(scrutinee.as_ref(), IrExpr::Var(v) if *v == target_var) {
                    return false;
                }
                stack.push((scrutinee, false));
                for b in branches {
                    stack.push((b.body.as_ref(), tail));
                    if let Some(f) = &b.fallback {
                        stack.push((f.as_ref(), false));
                    }
                }
            }
            IrExpr::CallCaseTarget {
                env_captures,
                arg_vars,
                ..
            } => {
                if env_captures.contains(&target_var) || arg_vars.contains(&target_var) {
                    return false;
                }
            }
            IrExpr::LoopContinue { args, .. } | IrExpr::CallLoop { args, .. } => {
                for a in args {
                    if matches!(a, IrExpr::Var(v) if *v == target_var) {
                        return false;
                    }
                    stack.push((a, false));
                }
                if let IrExpr::CallLoop { env_captures, .. } = node {
                    if env_captures.contains(&target_var) {
                        return false;
                    }
                }
            }
            IrExpr::MakeClosure { captures, .. } | IrExpr::MakeDelay { captures, .. } => {
                if captures.contains(&target_var) {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

#[cfg(test)]
pub fn delay_is_non_escaping(local: LocalId, body: &IrExpr, in_tail: bool) -> bool {
    delay_is_non_escaping_depth(local, body, in_tail, 0)
}

#[cfg(test)]
fn delay_is_non_escaping_depth(
    local: LocalId,
    body: &IrExpr,
    in_tail: bool,
    depth: usize,
) -> bool {
    if depth > MAX_DELAY_NESTING {
        return false;
    }
    let mut stack: Vec<(&IrExpr, bool)> = vec![(body, in_tail)];
    while let Some((node, tail)) = stack.pop() {
        match node {
            IrExpr::Var(VarRef::Local(id)) if *id == local => {
                // A bare use reached the generic walk: it is neither a
                // direct tail `Force` child nor a nested-`MakeDelay`
                // capture (both parents intercept below), so it escapes.
                return false;
            }
            IrExpr::Force { expr } => {
                if let IrExpr::Var(VarRef::Local(id)) = expr.as_ref() {
                    if *id == local {
                        if !tail {
                            return false;
                        }
                        continue;
                    }
                }
                stack.push((expr, false));
            }
            IrExpr::Let {
                local: d2,
                rhs,
                body: b2,
                ..
            } => {
                if *d2 == local {
                    // Shadowed (ids are unique per function, so this cannot
                    // name the same slot): fail closed.
                    return false;
                }
                if let IrExpr::MakeDelay { captures, .. } = rhs.as_ref() {
                    if captures.contains(&VarRef::Local(local)) {
                        // Chained join point: `d2` must itself be
                        // non-escaping for the whole chain to flatten. The
                        // rhs captures are validated by that recursion, so
                        // only `b2` still needs scanning for other uses.
                        if !delay_is_non_escaping_depth(*d2, b2, tail, depth + 1) {
                            return false;
                        }
                        stack.push((b2, tail));
                        continue;
                    }
                }
                stack.push((rhs, false));
                stack.push((b2, tail));
            }
            IrExpr::AddSteps { inner, .. } => stack.push((inner, tail)),
            IrExpr::Apply { func, arg } => {
                stack.push((func, false));
                stack.push((arg, false));
            }
            IrExpr::SaturatedBuiltin { args, .. } => {
                for a in args {
                    if matches!(a, IrExpr::Var(VarRef::Local(id)) if *id == local) {
                        return false;
                    }
                    stack.push((a, false));
                }
            }
            IrExpr::IfThenElse {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                if matches!(cond.as_ref(), IrExpr::Var(VarRef::Local(id)) if *id == local) {
                    return false;
                }
                stack.push((cond, false));
                stack.push((then_branch, tail));
                stack.push((else_branch, tail));
            }
            IrExpr::ChooseList {
                list,
                nil_branch,
                cons_branch,
                ..
            } => {
                if matches!(list.as_ref(), IrExpr::Var(VarRef::Local(id)) if *id == local) {
                    return false;
                }
                stack.push((list, false));
                stack.push((nil_branch, tail));
                stack.push((cons_branch, tail));
            }
            IrExpr::Constr { fields, .. } => {
                for f in fields {
                    if matches!(f, IrExpr::Var(VarRef::Local(id)) if *id == local) {
                        return false;
                    }
                    stack.push((f, false));
                }
            }
            IrExpr::Case {
                scrutinee,
                branches,
            } => {
                if matches!(scrutinee.as_ref(), IrExpr::Var(VarRef::Local(id)) if *id == local) {
                    return false;
                }
                stack.push((scrutinee, false));
                for b in branches {
                    // The emitter evaluates case fallbacks non-tail and
                    // inlines `direct` bodies non-tail, so any direct use
                    // here escapes; `direct` captures are checked below.
                    if let Some(direct) = &b.direct {
                        if direct.captures.contains(&VarRef::Local(local)) {
                            return false;
                        }
                    }
                    stack.push((&b.fallback, false));
                }
            }
            IrExpr::InlineCase {
                scrutinee,
                branches,
            } => {
                if matches!(scrutinee.as_ref(), IrExpr::Var(VarRef::Local(id)) if *id == local) {
                    return false;
                }
                stack.push((scrutinee, false));
                for b in branches {
                    stack.push((b.body.as_ref(), tail));
                    if let Some(f) = &b.fallback {
                        // Emitted via `emit_case_fallback` (non-tail).
                        stack.push((f.as_ref(), false));
                    }
                }
            }
            IrExpr::CallCaseTarget {
                env_captures,
                arg_vars,
                ..
            } => {
                if env_captures.contains(&VarRef::Local(local))
                    || arg_vars.contains(&VarRef::Local(local))
                {
                    return false;
                }
            }
            IrExpr::LoopContinue { args, .. } | IrExpr::CallLoop { args, .. } => {
                for a in args {
                    if matches!(a, IrExpr::Var(VarRef::Local(id)) if *id == local) {
                        return false;
                    }
                    stack.push((a, false));
                }
                if let IrExpr::CallLoop { env_captures, .. } = node {
                    if env_captures.contains(&VarRef::Local(local)) {
                        return false;
                    }
                }
            }
            IrExpr::MakeClosure { captures, .. } => {
                if captures.contains(&VarRef::Local(local)) {
                    return false;
                }
            }
            IrExpr::MakeDelay { captures, .. } => {
                // A bare (non-`Let`-bound) `MakeDelay` capturing `local`
                // has no join key to chain through: it escapes.
                if captures.contains(&VarRef::Local(local)) {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{DirectCaseTarget, IrCaseBranch};

    fn leaf_target(body: IrExpr) -> IrFunc {
        IrFunc {
            id: 7,
            kind: FuncKind::CaseTarget(1),
            param: None,
            env_len: 0,
            num_locals: 1,
            body,
            readback: None,
        }
    }

    #[test]
    fn small_leaf_body_is_eligible() {
        let t = leaf_target(IrExpr::Var(VarRef::Local(0)));
        assert_eq!(inline_eligible(&t), ScanOutcome::Inline { nodes: 1 });
    }

    #[test]
    fn large_body_is_rejected() {
        let mut body = IrExpr::Fixnum(0);
        for _ in 0..(MAX_INLINE_NODES + 10) {
            body = IrExpr::AddSteps {
                steps: 1,
                inner: Box::new(body),
            };
        }
        let t = leaf_target(body);
        assert_eq!(inline_eligible(&t), ScanOutcome::TooLarge);
    }

    #[test]
    fn loop_continue_body_is_rejected() {
        // A body that escapes to the enclosing loop header must stay outlined.
        let t = leaf_target(IrExpr::LoopContinue {
            args: vec![IrExpr::Fixnum(1)],
            steps: 1,
        });
        assert_eq!(inline_eligible(&t), ScanOutcome::Unsupported);
    }

    #[test]
    fn non_case_target_is_rejected() {
        let mut t = leaf_target(IrExpr::Var(VarRef::Local(0)));
        t.kind = FuncKind::Closure;
        assert_eq!(inline_eligible(&t), ScanOutcome::Unsupported);
        t.kind = FuncKind::Loop(1);
        assert_eq!(inline_eligible(&t), ScanOutcome::Unsupported);
    }

    #[test]
    fn capture_resolution_threads_through_frames() {
        // Inner frame captures name outer-scope slots; resolving them through
        // the outer frame yields bottom-scope refs with no capture collision.
        let outer_local_map = vec![10, 11];
        let outer_env_map = vec![VarRef::Local(3)];
        assert_eq!(
            resolve_capture(VarRef::Local(1), Some(&outer_local_map), None),
            VarRef::Local(11)
        );
        assert_eq!(
            resolve_capture(
                VarRef::Env(0),
                Some(&outer_local_map),
                Some(&outer_env_map)
            ),
            VarRef::Local(3)
        );
        // No active frame: identity.
        assert_eq!(resolve_capture(VarRef::Local(5), None, None), VarRef::Local(5));
        assert_eq!(resolve_capture(VarRef::Env(2), None, None), VarRef::Env(2));
    }

    fn force_of(local: LocalId) -> IrExpr {
        IrExpr::Force {
            expr: Box::new(IrExpr::Var(VarRef::Local(local))),
        }
    }

    fn delay_let(local: LocalId, captures: Vec<VarRef>, body: IrExpr) -> IrExpr {
        IrExpr::Let {
            local,
            rhs: Box::new(IrExpr::MakeDelay {
                func_id: 99,
                captures,
            }),
            body: Box::new(body),
            steps: 3,
        }
    }

    #[test]
    fn single_tail_force_is_non_escaping() {
        // `let d = delay in force d` in tail position: the join block case.
        assert!(delay_is_non_escaping(0, &force_of(0), true));
    }

    #[test]
    fn shared_join_block_across_branches() {
        // One continuation forced at the end of both `if` branches shares a
        // single join block (the `uplcc` `ifcont` pattern).
        let body = IrExpr::IfThenElse {
            cond: Box::new(IrExpr::Fixnum(1)),
            then_branch: Box::new(force_of(0)),
            else_branch: Box::new(force_of(0)),
            steps: 13,
        };
        assert!(delay_is_non_escaping(0, &body, true));
    }

    #[test]
    fn non_tail_force_escapes() {
        // The same shape in a `Let` rhs (non-tail) must keep the heap object:
        // a join-block jump would return early and skip the outer `Let`.
        assert!(!delay_is_non_escaping(0, &force_of(0), false));
        let body = IrExpr::Let {
            local: 7,
            rhs: Box::new(force_of(0)),
            body: Box::new(IrExpr::Var(VarRef::Local(7))),
            steps: 3,
        };
        assert!(!delay_is_non_escaping(0, &body, true));
    }

    #[test]
    fn chained_nested_delay_flattens() {
        // `let d0 = delay in (let d1 = delay[d0] in force d1)`, all tail:
        // forcing `d1` reaches `d0` through the chain, so both flatten.
        // (The checked body always excludes the binding `Let` itself.)
        let inner = delay_let(1, vec![VarRef::Local(0)], force_of(1));
        assert!(delay_is_non_escaping(0, &inner, true));
        assert!(delay_is_non_escaping(1, &force_of(1), true));
    }

    #[test]
    fn chained_nested_delay_tail_only() {
        // If the inner continuation is forced non-tail, the outer capture
        // escapes with it.
        let inner = IrExpr::Let {
            local: 7,
            rhs: Box::new(force_of(1)),
            body: Box::new(IrExpr::Var(VarRef::Local(7))),
            steps: 3,
        };
        let body = delay_let(1, vec![VarRef::Local(0)], inner);
        assert!(!delay_is_non_escaping(1, &body, true));
        assert!(!delay_is_non_escaping(0, &body, true));
    }

    #[test]
    fn closure_capture_escapes() {
        let body = IrExpr::MakeClosure {
            func_id: 5,
            captures: vec![VarRef::Local(0)],
        };
        assert!(!delay_is_non_escaping(0, &body, true));
    }

    #[test]
    fn builtin_operand_escapes() {
        let body = IrExpr::SaturatedBuiltin {
            builtin: crate::ast::Builtin::AddInteger,
            args: vec![IrExpr::Var(VarRef::Local(0)), IrExpr::Fixnum(1)],
            steps: 5,
        };
        assert!(!delay_is_non_escaping(0, &body, true));
    }

    #[test]
    fn unused_delay_is_non_escaping() {
        // Dead continuation: no uses at all; the emitter drops the block.
        assert!(delay_is_non_escaping(0, &IrExpr::Fixnum(1), true));
    }

    #[test]
    fn deep_let_chain_does_not_overflow() {
        // Thousands-deep `Let` chains (real programs) must not recurse.
        let mut body = force_of(0);
        for i in 1..5000u32 {
            body = IrExpr::Let {
                local: 100 + i,
                rhs: Box::new(IrExpr::Fixnum(1)),
                body: Box::new(body),
                steps: 3,
            };
        }
        assert!(delay_is_non_escaping(0, &body, true));
    }

    #[test]
    fn scan_counts_branches_and_fallbacks() {
        // Evaluation order and trap preservation rely on visiting *every*
        // sub-expression, including case fallbacks.
        let branch = IrCaseBranch {
            direct: Some(DirectCaseTarget {
                func_id: 1,
                arity: 1,
                captures: vec![],
            }),
            fallback: IrExpr::Fixnum(9),
        };
        let e = IrExpr::Case {
            scrutinee: Box::new(IrExpr::Fixnum(0)),
            branches: vec![branch],
        };
        // Case + scrutinee + fallback = 3 nodes.
        assert_eq!(scan_body(&e, 64), ScanOutcome::Inline { nodes: 3 });
    }
}
