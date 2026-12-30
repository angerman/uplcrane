//! Internal raw-i64 emission. Tagged values remain the only call/heap ABI.
use super::*;

impl FC<'_> {
    pub(super) fn range(&mut self, e: &IrExpr) -> Option<IntRange> {
        ranges::value_range(e, &mut self.local_ranges, &[], &self.ir.constants)
    }

    pub(super) fn emit_let(
        &mut self,
        local: u32,
        rhs: &IrExpr,
        body: &IrExpr,
        tail: bool,
        raw_result: bool,
    ) -> EResult<()> {
        let range = self.range(rhs);
        if range.is_some() {
            self.emit_raw_expr(rhs)?;
        } else {
            self.emit_expr(rhs, false)?;
        }
        self.f.local_set(self.locals[local as usize]);
        let old = std::mem::replace(&mut self.local_ranges[local as usize], range);
        if raw_result {
            self.emit_raw_expr(body)?;
        } else {
            self.emit_expr(body, tail)?;
        }
        self.local_ranges[local as usize] = old;
        Ok(())
    }

    /// The caller has a returned-fixnum proof. Unsupported producers still
    /// execute their full boxed implementation, including its exact traps.
    pub(super) fn emit_raw_expr(&mut self, e: &IrExpr) -> EResult<()> {
        match e {
            IrExpr::Var(VarRef::Local(i)) if self.local_ranges[*i as usize].is_some() => {
                self.f.local_get(self.locals[*i as usize]);
            }
            IrExpr::Fixnum(n) => {
                self.f.i64_const(n.wrapping_shl(1) >> 1);
            }
            IrExpr::Const(i) if self.const_vals[*i as usize] & 1 == 0 => {
                self.f.i64_const(self.const_vals[*i as usize] >> 1);
            }
            IrExpr::Let {
                local, rhs, body, ..
            } => self.emit_let(*local, rhs, body, false, true)?,
            IrExpr::AddSteps { inner, .. } => self.emit_raw_expr(inner)?,
            IrExpr::IfThenElse {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                if let Some(x) = unsigned_source(cond, then_branch, else_branch)
                    && self.range(x).is_some_and(|r| IntRange::I32.contains(r))
                {
                    self.emit_raw_expr(x)?;
                    self.f.i32_wrap_i64();
                    self.f.i64_extend_i32_u();
                } else {
                    self.emit_condition(cond)?;
                    self.f.if_(BlockType::Result(ValType::I64));
                    self.enter();
                    self.emit_raw_expr(then_branch)?;
                    self.f.else_();
                    self.emit_raw_expr(else_branch)?;
                    self.f.end();
                    self.leave();
                }
            }
            IrExpr::SaturatedBuiltin { builtin, args, .. }
                if self.emit_raw_builtin(*builtin, args)? => {}
            _ => {
                self.emit_expr(e, false)?;
                self.f.i64_const(1);
                self.f.i64_shr_s();
            }
        }
        Ok(())
    }

    /// Proven operands use direct operations. Unknown MemLoadU32 addresses use
    /// one compact guard; other unknown operands retain the shared fallback.
    pub(super) fn emit_raw_builtin(&mut self, b: Builtin, args: &[IrExpr]) -> EResult<bool> {
        use Builtin::*;
        if !matches!(
            b,
            I32Add
                | I32Sub
                | I32Mul
                | I32And
                | I32Or
                | I32Xor
                | I32Shl
                | I32ShrU
                | I32Sar
                | I32DivS
                | I32DivU
                | I32RemS
                | I32RemU
                | AddInteger
                | SubtractInteger
                | MultiplyInteger
                | FixedMul16
                | FixedDiv16
                | MemLoadI8
                | MemLoadU8
                | MemLoadI16
                | MemLoadU16
                | MemLoadI32
                | MemLoadU32
        ) {
            return Ok(false);
        }
        let rs: Vec<_> = args.iter().map(|a| self.range(a)).collect();
        if self.outline_builtins && b == MemLoadU32 && rs[0].is_none() {
            // Named profiles identify this leaf call as a dominant cost in
            // large closures. One rotated-tag/bounds guard handles the common
            // fixnum address; keep the shared exact conversion/trap fallback.
            let a = self.temp()?;
            self.emit_expr(&args[0], false)?;
            self.f.local_set(a);
            self.f.local_get(a);
            self.f.i64_const(1);
            self.f.sink().i64_rotr();
            self.f.i64_const(self.guest_mem as i64 - 4);
            self.f.i64_le_u();
            self.f.if_(BlockType::Result(ValType::I64));
            self.enter();
            self.raw(a);
            self.f.i32_wrap_i64();
            self.f.i32_load(memarg(2));
            self.f.i64_extend_i32_u();
            self.f.else_();
            let slot = SHARED_BUILTINS.iter().position(|op| *op == b).unwrap();
            self.f.local_get(a);
            self.f.call(self.helpers.saturated_base + slot as u32);
            self.f.i64_const(1);
            self.f.i64_shr_s();
            self.f.end();
            self.leave();
            self.temp_release(1);
            return Ok(true);
        }
        if rs.iter().any(Option::is_none) || ranges::builtin_range(b, &rs).is_none() {
            return Ok(false);
        }
        match b {
            I32Add | I32Sub | I32Mul | I32And | I32Or | I32Xor | I32Shl | I32ShrU | I32Sar => {
                self.emit_raw_expr(&args[0])?;
                self.f.i32_wrap_i64();
                self.emit_raw_expr(&args[1])?;
                self.f.i32_wrap_i64();
                match b {
                    I32Add => self.f.i32_add(),
                    I32Sub => self.f.i32_sub(),
                    I32Mul => self.f.i32_mul(),
                    I32And => self.f.i32_and(),
                    I32Or => self.f.i32_or(),
                    I32Xor => self.f.i32_xor(),
                    I32Shl => self.f.i32_shl(),
                    I32ShrU => self.f.i32_shr_u(),
                    _ => self.f.i32_shr_s(),
                };
                // Even the unsigned shift builtin returns a signed i32 word.
                self.f.i64_extend_i32_s();
            }
            I32DivS | I32DivU | I32RemS | I32RemU => {
                let x = self.temp()?;
                let y = self.temp()?;
                for (arg, dst) in args.iter().zip([x, y]) {
                    self.emit_raw_expr(arg)?;
                    self.f.i32_wrap_i64();
                    self.f.i64_extend_i32_s();
                    self.f.local_set(dst);
                }
                self.f.local_get(y);
                self.f.i64_const(0);
                self.f.i64_eq();
                self.f.if_(BlockType::Empty);
                self.enter();
                self.trap_call(E_DIV_ZERO);
                self.f.drop();
                self.f.end();
                self.leave();
                if b == I32DivS {
                    self.f.local_get(x);
                    self.f.i64_const(i32::MIN as i64);
                    self.f.i64_eq();
                    self.f.local_get(y);
                    self.f.i64_const(-1);
                    self.f.i64_eq();
                    self.f.i32_and();
                    self.f.if_(BlockType::Empty);
                    self.enter();
                    self.trap_call(E_TYPE);
                    self.f.drop();
                    self.f.end();
                    self.leave();
                }
                self.f.local_get(x);
                self.f.i32_wrap_i64();
                self.f.local_get(y);
                self.f.i32_wrap_i64();
                match b {
                    I32DivS => self.f.i32_div_s(),
                    I32DivU => self.f.i32_div_u(),
                    I32RemS => self.f.i32_rem_s(),
                    _ => self.f.i32_rem_u(),
                };
                // WASM rem_s(MIN, -1) is zero; only div_s traps on that pair.
                self.f.i64_extend_i32_s();
                self.temp_release(2);
            }
            AddInteger | SubtractInteger | MultiplyInteger => {
                self.emit_raw_expr(&args[0])?;
                self.emit_raw_expr(&args[1])?;
                match b {
                    AddInteger => self.f.i64_add(),
                    SubtractInteger => self.f.i64_sub(),
                    _ => self.f.i64_mul(),
                };
            }
            FixedMul16 => {
                for a in args {
                    self.emit_raw_expr(a)?;
                    self.f.i32_wrap_i64();
                    self.f.i64_extend_i32_s();
                }
                self.f.i64_mul();
                self.f.i64_const(16);
                self.f.i64_shr_s();
                self.f.i32_wrap_i64();
                self.f.i64_extend_i32_s();
            }
            FixedDiv16 => {
                let x = self.temp()?;
                let y = self.temp()?;
                for (arg, dst) in args.iter().zip([x, y]) {
                    self.emit_raw_expr(arg)?;
                    self.f.i32_wrap_i64();
                    self.f.i64_extend_i32_s();
                    self.f.local_set(dst);
                }
                // abs(x) and abs(y) fit i64, including i32::MIN.
                for v in [x, y] {
                    self.f.local_get(v);
                    self.f.local_get(v);
                    self.f.i64_const(63);
                    self.f.i64_shr_s();
                    self.f.i64_xor();
                    self.f.local_get(v);
                    self.f.i64_const(63);
                    self.f.i64_shr_s();
                    self.f.i64_sub();
                    if v == x {
                        self.f.i64_const(14);
                        self.f.i64_shr_u();
                    }
                }
                self.f.i64_ge_u();
                self.f.if_(BlockType::Result(ValType::I64));
                self.enter();
                self.f.i64_const(i32::MIN as i64);
                self.f.i64_const(i32::MAX as i64);
                self.f.local_get(x);
                self.f.local_get(y);
                self.f.i64_xor();
                self.f.i64_const(0);
                self.f.i64_lt_s();
                self.f.select();
                self.f.else_();
                // A zero divisor always took the saturation branch above.
                self.f.local_get(x);
                self.f.i64_const(16);
                self.f.i64_shl();
                self.f.local_get(y);
                self.f.i64_div_s();
                self.f.i32_wrap_i64();
                self.f.i64_extend_i32_s();
                self.f.end();
                self.leave();
                self.temp_release(2);
            }
            _ => {
                let width = match b {
                    MemLoadI8 | MemLoadU8 => 1,
                    MemLoadI16 | MemLoadU16 => 2,
                    _ => 4,
                };
                let a = self.temp()?;
                self.emit_raw_expr(&args[0])?;
                self.f.local_set(a);
                self.emit_guest_bound(a, rs[0].unwrap(), width);
                self.f.local_get(a);
                self.f.i32_wrap_i64();
                match b {
                    MemLoadI8 => {
                        self.f.i32_load8_s(memarg(0));
                        self.f.i64_extend_i32_s();
                    }
                    MemLoadU8 => {
                        self.f.i32_load8_u(memarg(0));
                        self.f.i64_extend_i32_u();
                    }
                    MemLoadI16 => {
                        self.f.i32_load16_s(memarg(1));
                        self.f.i64_extend_i32_s();
                    }
                    MemLoadU16 => {
                        self.f.i32_load16_u(memarg(1));
                        self.f.i64_extend_i32_u();
                    }
                    MemLoadI32 => {
                        self.f.i32_load(memarg(2));
                        self.f.i64_extend_i32_s();
                    }
                    _ => {
                        self.f.i32_load(memarg(2));
                        self.f.i64_extend_i32_u();
                    }
                }
                self.temp_release(1);
            }
        }
        Ok(true)
    }

    fn emit_guest_bound(&mut self, addr: u32, range: IntRange, width: i64) {
        let limit = self.guest_mem as i64 - width;
        if range.lo >= 0 && range.hi <= limit {
            return;
        }
        self.f.local_get(addr);
        if IntRange::WORD.contains(range) {
            self.f.i32_wrap_i64();
            self.f.i32_const(limit as i32);
            self.f.sink().i32_gt_u();
        } else {
            self.f.i64_const(limit);
            self.f.i64_gt_u();
        }
        self.f.if_(BlockType::Empty);
        self.enter();
        self.trap_call(E_OOB);
        self.f.drop();
        self.f.end();
        self.leave();
    }

    pub(super) fn emit_raw_store(&mut self, b: Builtin, args: &[IrExpr]) -> EResult<bool> {
        let width = match b {
            Builtin::MemStore8 => 1,
            Builtin::MemStore16 => 2,
            Builtin::MemStore32 => 4,
            Builtin::MemStore64 => 8,
            _ => return Ok(false),
        };
        let Some(addr) = self.range(&args[0]) else {
            return Ok(false);
        };
        let raw_value = self.range(&args[1]).is_some();
        let a = self.temp()?;
        let v = self.temp()?;
        // Evaluate both operands before checking bounds, as on the boxed path.
        self.emit_raw_expr(&args[0])?;
        self.f.local_set(a);
        if raw_value {
            self.emit_raw_expr(&args[1])?;
        } else {
            self.emit_expr(&args[1], false)?;
        }
        self.f.local_set(v);
        if !raw_value {
            self.cond_fix(v);
            self.f.if_(BlockType::Result(ValType::I64));
            self.enter();
        }
        self.emit_guest_bound(a, addr, width);
        self.f.local_get(a);
        self.f.i32_wrap_i64();
        if raw_value {
            self.f.local_get(v);
        } else {
            self.raw(v);
        }
        if width != 8 {
            self.f.i32_wrap_i64();
        }
        match width {
            1 => self.f.i32_store8(memarg(0)),
            2 => self.f.i32_store16(memarg(1)),
            4 => self.f.i32_store(memarg(2)),
            _ => self.f.i64_store(memarg(3)),
        };
        self.f.i64_const(VAL_UNIT as i64);
        if !raw_value {
            // Conversion of the value precedes the guest bounds error on the
            // boxed path. Delegate it before reporting OOB for an odd value.
            self.f.else_();
            self.f.local_get(a);
            self.f.i64_const(1);
            self.f.i64_shl();
            self.f.local_get(v);
            let slot = SHARED_BUILTINS.iter().position(|op| *op == b).unwrap();
            self.f.call(self.helpers.saturated_base + slot as u32);
            self.f.end();
            self.leave();
        }
        self.temp_release(2);
        Ok(true)
    }

    pub(super) fn emit_known_load64(&mut self, b: Builtin, args: &[IrExpr]) -> EResult<bool> {
        if b != Builtin::MemLoadI64 {
            return Ok(false);
        }
        let Some(range) = self.range(&args[0]) else {
            return Ok(false);
        };
        let v = self.temp()?;
        self.emit_raw_expr(&args[0])?;
        self.f.local_set(v);
        self.emit_guest_bound(v, range, 8);
        self.f.local_get(v);
        self.f.i32_wrap_i64();
        self.f.i64_load(memarg(3));
        self.f.local_set(v);
        self.f.local_get(v);
        self.f.i64_const(1);
        self.f.i64_shl();
        self.f.i64_const(1);
        self.f.i64_shr_s();
        self.f.local_get(v);
        self.f.i64_eq();
        self.f.if_(BlockType::Result(ValType::I64));
        self.enter();
        self.f.local_get(v);
        self.f.i64_const(1);
        self.f.i64_shl();
        self.f.else_();
        self.f.local_get(v);
        self.f.call(self.helpers.bi_from_i64);
        self.f.end();
        self.leave();
        self.temp_release(1);
        Ok(true)
    }

    pub(super) fn emit_known_integer(
        &mut self,
        b: Builtin,
        args: &[IrExpr],
        predicate: bool,
    ) -> EResult<bool> {
        let (Some(ar), Some(br)) = (self.range(&args[0]), self.range(&args[1])) else {
            return Ok(false);
        };
        let compare = matches!(
            b,
            Builtin::EqualsInteger | Builtin::LessThanInteger | Builtin::LessThanEqualsInteger
        );
        if compare {
            self.emit_raw_expr(&args[0])?;
            self.emit_raw_expr(&args[1])?;
            self.emit_compare_op(b);
            if !predicate {
                self.f.i64_extend_i32_u();
                self.f.i64_const(3);
                self.f.i64_shl();
                self.f.i64_const(VAL_FALSE as i64);
                self.f.i64_add();
            }
            return Ok(true);
        }
        if self.emit_raw_builtin(b, args)? {
            self.f.i64_const(1);
            self.f.i64_shl();
            return Ok(true);
        }
        if b == Builtin::MultiplyInteger {
            let (lo, hi) = ar.product(br);
            if lo < i64::MIN as i128 || hi > i64::MAX as i128 {
                return Ok(false);
            }
        }
        let a = self.temp()?;
        let c = self.temp()?;
        let r = self.temp()?;
        self.emit_raw_expr(&args[0])?;
        self.f.local_set(a);
        self.emit_raw_expr(&args[1])?;
        self.f.local_set(c);
        self.f.local_get(a);
        self.f.local_get(c);
        match b {
            Builtin::AddInteger => self.f.i64_add(),
            Builtin::SubtractInteger => self.f.i64_sub(),
            _ => self.f.i64_mul(),
        };
        self.f.local_set(r);
        // Fixnum add/sub cannot overflow i64. Multiplication reaches here only
        // when its full mathematical product fits i64 (including MIN32²).
        self.f.local_get(r);
        self.f.i64_const(1);
        self.f.i64_shl();
        self.f.i64_const(1);
        self.f.i64_shr_s();
        self.f.local_get(r);
        self.f.i64_eq();
        self.f.if_(BlockType::Result(ValType::I64));
        self.enter();
        self.f.local_get(r);
        self.f.i64_const(1);
        self.f.i64_shl();
        self.f.else_();
        for v in [a, c] {
            self.f.local_get(v);
            self.f.i64_const(1);
            self.f.i64_shl();
        }
        self.f.call(match b {
            Builtin::AddInteger => self.helpers.add_int,
            Builtin::SubtractInteger => self.helpers.sub_int,
            _ => self.helpers.mul_int,
        });
        self.f.end();
        self.leave();
        self.temp_release(3);
        Ok(true)
    }
}
