//! Re-export of the shared [`crate::iranges`] analysis (zero duplication:
//! the WASM backend and the Cranelift Tier-2 JIT unbox the same programs).
pub(crate) use crate::iranges::*;
