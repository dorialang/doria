//! Turns a module into object code, and measures and walks what is in it.

use inkwell::llvm_sys::core::{
    LLVMGetBasicBlockParent, LLVMGetCalledValue, LLVMGetFirstUse, LLVMGetInstructionParent,
    LLVMGetNextUse, LLVMGetNumOperands, LLVMGetOperandUse, LLVMGetUser, LLVMIsACallInst,
    LLVMIsAFunction, LLVMIsAGlobalVariable, LLVMIsAInstruction,
};
use inkwell::llvm_sys::prelude::LLVMValueRef;
use inkwell::module::Module;
use inkwell::targets::{FileType, TargetMachine};
use inkwell::values::{CallSiteValue, FunctionValue};

use super::backend_failure;
use crate::backend::BackendError;

/// The object of `module`, which has been optimized for `machine`.
pub(super) fn object(
    module: &Module<'_>,
    machine: &TargetMachine,
) -> Result<Vec<u8>, BackendError> {
    let object = machine
        .write_to_memory_buffer(module, FileType::Object)
        .map_err(|error| backend_failure(format!("LLVM object emission failed: {error}")))?;
    Ok(object.as_slice().to_vec())
}

pub(super) fn instruction_count(function: FunctionValue<'_>) -> usize {
    function
        .get_basic_block_iter()
        .map(|block| block.get_instructions().count())
        .sum()
}

/// What refers to a function or variable, by address.
pub(super) enum User {
    /// A function that calls it, without using its address otherwise.
    Caller(usize),
    Function(usize),
    Variable(usize),
}

/// Visits every call that enters `function`.
pub(super) fn for_each_call<'ctx>(
    function: LLVMValueRef,
    visit: &mut impl FnMut(CallSiteValue<'ctx>),
) {
    // SAFETY: `function` belongs to a live module, and so do its users.
    unsafe {
        let mut each = LLVMGetFirstUse(function);
        while !each.is_null() {
            let user = LLVMGetUser(each);
            if !LLVMIsACallInst(user).is_null() && LLVMGetCalledValue(user) == function {
                visit(CallSiteValue::new(user));
            }
            each = LLVMGetNextUse(each);
        }
    }
}

/// Visits every function and variable whose definition refers to `value`,
/// directly or through a constant.
pub(super) fn for_each_user(value: LLVMValueRef, visit: &mut impl FnMut(User)) {
    // SAFETY: `value` belongs to a live module, and every use, user and parent
    // LLVM returns for it belongs to the same module.
    unsafe {
        let mut each = LLVMGetFirstUse(value);
        while !each.is_null() {
            let user = LLVMGetUser(each);
            if !LLVMIsAInstruction(user).is_null() {
                let function = LLVMGetBasicBlockParent(LLVMGetInstructionParent(user));
                // The function that a call enters is its last operand.
                let called = LLVMGetNumOperands(user) - 1;
                if !LLVMIsACallInst(user).is_null()
                    && LLVMGetOperandUse(user, called as u32) == each
                {
                    visit(User::Caller(function as usize));
                } else {
                    visit(User::Function(function as usize));
                }
            } else if !LLVMIsAFunction(user).is_null() {
                visit(User::Function(user as usize));
            } else if !LLVMIsAGlobalVariable(user).is_null() {
                visit(User::Variable(user as usize));
            } else {
                for_each_user(user, visit);
            }
            each = LLVMGetNextUse(each);
        }
    }
}
