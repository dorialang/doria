//! Keeps LLVM from folding a program into a few enormous functions.
//!
//! LLVM copies a private function that one place calls into its caller, however
//! large it is, because the original then disappears. In a program whose parts
//! each have one caller, whole call trees end up in one function. Several LLVM
//! passes take time that grows with the square of a function's size, and the
//! saved calls are too few to notice when each does that much work.
//!
//! A caller therefore takes in such functions only while the result stays
//! below [`MERGED_INSTRUCTIONS`]. The smallest go first, since their calls
//! weigh the most. Functions called from several places follow LLVM's own
//! rules, and so does every program whose call trees are smaller than that.

use inkwell::attributes::{Attribute, AttributeLoc};
use inkwell::llvm_sys::core::{
    LLVMGetBasicBlockParent, LLVMGetCalledValue, LLVMGetFirstUse, LLVMGetInstructionParent,
    LLVMGetNextUse, LLVMGetUser, LLVMIsACallInst,
};
use inkwell::module::{Linkage, Module};
use inkwell::values::{AsValueRef, FunctionValue};

use super::machine_code::instruction_count;
use crate::collections::HashMap;

/// The instructions, before optimization, that a function may reach by taking
/// in the functions only it calls.
pub(super) const MERGED_INSTRUCTIONS: usize = 2_000;

pub(super) fn limit_merging(module: &Module<'_>) {
    let functions: Vec<FunctionValue<'_>> = module.get_functions().collect();
    let numbers: HashMap<usize, usize> = functions
        .iter()
        .enumerate()
        .map(|(number, function)| (function.as_value_ref() as usize, number))
        .collect();
    let sizes: Vec<usize> = functions.iter().copied().map(instruction_count).collect();
    let mut only_caller = vec![None; functions.len()];
    for (number, function) in functions.iter().enumerate() {
        if sizes[number] > 0 && function.get_linkage() == Linkage::Internal {
            if let Some(caller) = caller_of(*function).map(|caller| numbers[&caller]) {
                only_caller[number] = Some(caller);
            }
        }
    }
    for (number, separate) in separate(sizes, &only_caller, MERGED_INSTRUCTIONS)
        .into_iter()
        .enumerate()
    {
        if separate {
            keep_separate(functions[number]);
        }
    }
}

/// Keeps `function` out of the functions that call it.
pub(super) fn keep_separate(function: FunctionValue<'_>) {
    let context = function.get_type().get_context();
    let noinline = Attribute::get_named_enum_kind_id("noinline");
    let noinline = context.create_enum_attribute(noinline, 0);
    function.add_attribute(AttributeLoc::Function, noinline);
}

/// Which functions stay out of the function that alone calls them, so that
/// none grows beyond `limit` instructions by taking others in. `sizes` counts
/// each function's instructions.
pub(super) fn separate(
    mut sizes: Vec<usize>,
    only_caller: &[Option<usize>],
    limit: usize,
) -> Vec<bool> {
    let mut separate = vec![false; sizes.len()];
    let mut callees = vec![Vec::new(); sizes.len()];
    for (number, caller) in only_caller.iter().enumerate() {
        if let Some(caller) = caller {
            callees[*caller].push(number);
        }
    }
    // Callees first, so that a function's size includes what it has taken in.
    let mut waiting: Vec<usize> = callees.iter().map(Vec::len).collect();
    let mut ready: Vec<usize> = (0..sizes.len())
        .filter(|number| waiting[*number] == 0)
        .collect();
    while let Some(number) = ready.pop() {
        let mut inner = std::mem::take(&mut callees[number]);
        inner.sort_by_key(|callee| (sizes[*callee], *callee));
        for callee in inner {
            let merged = sizes[number] + sizes[callee];
            if merged > limit {
                separate[callee] = true;
            } else {
                sizes[number] = merged;
            }
        }
        if let Some(caller) = only_caller[number] {
            waiting[caller] -= 1;
            if waiting[caller] == 0 {
                ready.push(caller);
            }
        }
    }
    separate
}

/// The function that holds the only use of `function`, when that is a call.
fn caller_of(function: FunctionValue<'_>) -> Option<usize> {
    let value = function.as_value_ref();
    // SAFETY: `function` belongs to a live module, and so does everything LLVM
    // returns for its uses.
    unsafe {
        let first = LLVMGetFirstUse(value);
        if first.is_null() || !LLVMGetNextUse(first).is_null() {
            return None;
        }
        let call = LLVMIsACallInst(LLVMGetUser(first));
        if call.is_null() || LLVMGetCalledValue(call) != value {
            return None;
        }
        Some(LLVMGetBasicBlockParent(LLVMGetInstructionParent(call)) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen_llvm::{build_module, host_target_machine};
    use inkwell::context::Context;

    /// Functions of about the same size, each called once by `main`.
    fn kept_separate(functions: usize) -> usize {
        let mut source = String::new();
        for index in 0..functions {
            source.push_str(&format!(
                "function work{index}(int $size): int\n{{\n    let writable $total = $size;\n"
            ));
            for step in 1..20 {
                source.push_str(&format!(
                    "    $total = ($total * {step} + {index}) % 1000003;\n"
                ));
            }
            source.push_str("    return $total;\n}\n");
        }
        source.push_str("function main(): void\n{\n    let writable $sum = 0;\n");
        for index in 0..functions {
            source.push_str(&format!("    $sum = work{index}($sum);\n"));
        }
        source.push_str("    echo $sum;\n}\n");
        let program = crate::lower_source_to_mir("callers.doria", source).unwrap();
        let machine = host_target_machine().unwrap();
        let context = Context::create();
        let module = build_module(&context, &machine, &program, None, None).unwrap();
        limit_merging(&module);
        let separate = Attribute::get_named_enum_kind_id("noinline");
        let work = module.get_functions().filter(|function| {
            function.get_name().to_string_lossy().contains("work")
                && function
                    .get_enum_attribute(AttributeLoc::Function, separate)
                    .is_some()
        });
        work.count()
    }

    #[test]
    fn a_function_takes_in_only_so_many_others() {
        assert_eq!(kept_separate(2), 0);
        let separate = kept_separate(60);
        assert!((1..60).contains(&separate), "{separate}");
    }
}
