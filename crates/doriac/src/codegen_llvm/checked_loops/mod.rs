//! Runs loops without the checks that a test in front of them can replace.
//!
//! Doria checks every index and every integer operation. In a loop such a
//! check is one more way out in every round. LLVM turns a loop into vector
//! instructions only when it has one way out, so a loop with checks costs
//! several times the check itself.
//!
//! Most checks in a loop depend on the round number alone: an index counts up
//! to a limit that is known before the loop starts. This pass writes a guard
//! in front of the loop that tests the first and the last round, and a copy
//! of the loop without those checks. When a test fails the original loop
//! runs, so a program that breaks a rule stops in the same round, after the
//! same effects and with the same message.
//!
//! A write to an element also looks whether the collection keeps an index
//! for searches, which the runtime then has to discard. That does not change
//! while the loop runs either, and the copy has no call to the runtime left.
//!
//! A sum of what the loop reads is another matter, because the numbers decide
//! whether it overflows. `sums` leaves such a check to the end of the loop.
//!
//! The pass runs between LLVM's simplification of the program and the passes
//! that unroll and vectorize loops.

mod copy;
mod guard;
mod ir;
mod memory;
mod shape;
mod sums;

use inkwell::module::Module;

use ir::Writer;
use shape::Shape;

/// Copies the loops of `module` that a guard can free of checks.
pub(super) fn leave_out_checks(module: &Module<'_>) {
    let writer = Writer::new(module);
    for blocks in writer.functions() {
        for found in shape::innermost_loops(&blocks) {
            if let Some(shape) = Shape::of(&found, &writer) {
                copy::copy_without_checks(&writer, &shape);
            }
        }
    }
}
