//! Keeps the sums LLVM rewrites in loops short.
//!
//! LLVM's loop strength reduction expands an integer used in a loop into the
//! sum of everything it was computed from. It tries every way to split that
//! sum, up to three splits deep, and rates each part up to seven levels deep.
//! It limits the depth but not the number of terms, so a program that carries
//! a running total through many loops could compile for minutes.
//!
//! `freeze` returns its operand unchanged and needs no machine code. LLVM
//! treats its result as a value of its own, so freezing a long sum ends the
//! expansion there. Index arithmetic has a few terms and stays as it is.

use inkwell::basic_block::BasicBlock;
use inkwell::builder::Builder;
use inkwell::llvm_sys::core::{LLVMBuildFreeze, LLVMReplaceAllUsesWith, LLVMSetOperand};
use inkwell::module::Module;
use inkwell::types::AnyTypeEnum;
use inkwell::values::{
    AsValueRef, BasicValue, BasicValueEnum, FunctionValue, InstructionOpcode, InstructionValue,
};

use crate::collections::{HashMap, HashSet};

/// The terms a sum may have before it is frozen.
const MAXIMUM_TERMS: u32 = 16;

/// Freezes every integer in `module` whose sum has more than
/// [`MAXIMUM_TERMS`] terms.
pub(super) fn limit_sum_terms(module: &Module<'_>) {
    let builder = module.get_context().create_builder();
    for function in module.get_functions() {
        limit_function(&builder, function);
    }
}

fn limit_function<'ctx>(builder: &Builder<'ctx>, function: FunctionValue<'ctx>) {
    let mut terms = HashMap::<usize, u32>::default();
    for block in reverse_postorder(function) {
        let mut instruction = block.get_first_instruction();
        while let Some(current) = instruction {
            instruction = current.get_next_instruction();
            let count = sum_terms(current, &terms);
            if count > MAXIMUM_TERMS && matches!(current.get_type(), AnyTypeEnum::IntType(_)) {
                freeze(builder, current);
            } else if count > 1 {
                terms.insert(current.as_value_ref() as usize, count);
            }
        }
    }
}

/// How many terms LLVM's scalar evolution writes for `instruction`, at most.
/// A value it does not look into is one term.
fn sum_terms(instruction: InstructionValue<'_>, terms: &HashMap<usize, u32>) -> u32 {
    use InstructionOpcode as Opcode;
    let operand_terms = |count: u32| {
        (0..count)
            .filter_map(|index| instruction.get_operand(index)?.value())
            .filter(|value| !is_constant(value))
            .map(|value| {
                terms
                    .get(&(value.as_value_ref() as usize))
                    .copied()
                    .unwrap_or(1)
            })
            .fold(0_u32, u32::saturating_add)
            .max(1)
    };
    match instruction.get_opcode() {
        Opcode::Add
        | Opcode::Sub
        | Opcode::Mul
        | Opcode::Shl
        | Opcode::LShr
        | Opcode::UDiv
        | Opcode::URem
        | Opcode::And
        | Opcode::Or
        | Opcode::Xor
        | Opcode::GetElementPtr
        | Opcode::Trunc
        | Opcode::ZExt
        | Opcode::SExt
        | Opcode::PtrToInt
        | Opcode::IntToPtr
        | Opcode::Select
        | Opcode::ExtractValue
        | Opcode::Phi => operand_terms(instruction.get_num_operands()),
        Opcode::Call if calls_arithmetic(instruction) => {
            operand_terms(instruction.get_num_operands() - 1)
        }
        _ => 1,
    }
}

fn is_constant(value: &BasicValueEnum<'_>) -> bool {
    match value {
        BasicValueEnum::IntValue(value) => value.is_const(),
        BasicValueEnum::PointerValue(value) => value.is_const(),
        _ => false,
    }
}

/// Whether `call` is an intrinsic scalar evolution reads as arithmetic.
fn calls_arithmetic(call: InstructionValue<'_>) -> bool {
    let Some(BasicValueEnum::PointerValue(callee)) = call
        .get_num_operands()
        .checked_sub(1)
        .and_then(|index| call.get_operand(index)?.value())
    else {
        return false;
    };
    let name = callee.get_name().to_bytes();
    name.starts_with(b"llvm.")
        && [".with.overflow.", ".sat.", "max.", "min.", ".abs."]
            .iter()
            .any(|part| {
                name.windows(part.len())
                    .any(|window| window == part.as_bytes())
            })
}

/// Makes every use of `value` read a frozen copy.
fn freeze<'ctx>(builder: &Builder<'ctx>, value: InstructionValue<'ctx>) {
    let block = value
        .get_parent()
        .expect("an instruction of a function is in a block");
    let mut next = value.get_next_instruction();
    while let Some(phi) = next.filter(|next| next.get_opcode() == InstructionOpcode::Phi) {
        next = phi.get_next_instruction();
    }
    builder.position_at(
        block,
        &next.expect("an integer instruction is not the end of its block"),
    );
    // SAFETY: the builder stands after `value` in its block, so `value` is
    // available there and the copy is available to every use of `value`.
    // Setting the operand restores the one use that reads `value` itself.
    unsafe {
        let copy = LLVMBuildFreeze(builder.as_mut_ptr(), value.as_value_ref(), c"".as_ptr());
        LLVMReplaceAllUsesWith(value.as_value_ref(), copy);
        LLVMSetOperand(copy, 0, value.as_value_ref());
    }
}

/// The blocks that can run, each before the blocks it leads to except along
/// the back edge of a loop.
fn reverse_postorder(function: FunctionValue<'_>) -> Vec<BasicBlock<'_>> {
    let Some(entry) = function.get_first_basic_block() else {
        return Vec::new();
    };
    let mut seen = HashSet::default();
    seen.insert(entry.as_mut_ptr() as usize);
    let mut order = Vec::new();
    let mut open = vec![(entry, successors(entry))];
    while let Some((block, rest)) = open.last_mut() {
        if let Some(next) = rest.pop() {
            if seen.insert(next.as_mut_ptr() as usize) {
                open.push((next, successors(next)));
            }
        } else {
            order.push(*block);
            open.pop();
        }
    }
    order.reverse();
    order
}

fn successors(block: BasicBlock<'_>) -> Vec<BasicBlock<'_>> {
    let Some(terminator) = block.get_terminator() else {
        return Vec::new();
    };
    (0..terminator.get_num_operands())
        .filter_map(|index| terminator.get_operand(index)?.block())
        .collect()
}
