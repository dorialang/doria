//! Turns an optimized module into object code on every available core.
//!
//! LLVM optimizes a program as one module, so that every function can use what
//! is known of the others. Turning the result into machine code looks at one
//! function at a time. A large module is therefore cut into parts of whole
//! functions, and each part becomes an object of its own. The linker joins
//! them into the program that one object would give.
//!
//! The parts depend on the module alone, never on the machine that builds it,
//! so the same program always gives the same objects.

use inkwell::context::Context;
use inkwell::llvm_sys::core::{
    LLVMGetBasicBlockParent, LLVMGetFirstUse, LLVMGetInstructionParent, LLVMGetNextUse,
    LLVMGetUser, LLVMIsAFunction, LLVMIsAGlobalVariable, LLVMIsAInstruction,
};
use inkwell::llvm_sys::prelude::LLVMValueRef;
use inkwell::memory_buffer::MemoryBuffer;
use inkwell::module::{Linkage, Module};
use inkwell::passes::PassBuilderOptions;
use inkwell::targets::{FileType, TargetMachine};
use inkwell::values::{AsValueRef, FunctionValue, GlobalValue};
use inkwell::GlobalVisibility;

use super::{backend_failure, host_target_machine};
use crate::backend::BackendError;
use crate::collections::HashMap;

/// The instructions a part holds at least. A smaller part costs more to set up
/// than it saves.
const PART_INSTRUCTIONS: usize = 4_000;
const MAXIMUM_PARTS: usize = 8;

/// The objects of `module`, which has been optimized for `machine`.
pub(super) fn emit(
    module: &Module<'_>,
    machine: &TargetMachine,
) -> Result<Vec<Vec<u8>>, BackendError> {
    let Some(parts) = Parts::of(module) else {
        return Ok(vec![object(module, machine)?]);
    };
    parts.share(module);
    let bitcode = module.write_bitcode_to_memory();
    let bitcode = bitcode.as_slice();
    let emitted = crate::parallel::map_each(parts.count, |part| parts.emit(part, bitcode));
    emitted.into_iter().collect()
}

pub(super) fn object(
    module: &Module<'_>,
    machine: &TargetMachine,
) -> Result<Vec<u8>, BackendError> {
    let object = machine
        .write_to_memory_buffer(module, FileType::Object)
        .map_err(|error| backend_failure(format!("LLVM object emission failed: {error}")))?;
    Ok(object.as_slice().to_vec())
}

/// Which part defines each function and variable, by its place in the module.
struct Parts {
    count: usize,
    functions: Vec<usize>,
    variables: Vec<usize>,
}

impl Parts {
    /// How to cut `module`, or `None` when it stays whole.
    fn of(module: &Module<'_>) -> Option<Self> {
        let sizes: Vec<usize> = module.get_functions().map(instruction_count).collect();
        let total: usize = sizes.iter().sum();
        let largest = sizes.iter().copied().max().unwrap_or(0);
        let count = (total / PART_INSTRUCTIONS)
            .min(MAXIMUM_PARTS)
            // One function never spreads over two parts.
            .min(total.div_ceil(largest.max(1)));
        // A list that LLVM gathers from every module has no single owner.
        let gathered = module
            .get_globals()
            .any(|variable| variable.get_linkage() == Linkage::Appending);
        if count < 2 || gathered {
            return None;
        }
        let mut before = 0;
        let functions: Vec<usize> = sizes
            .iter()
            .map(|size| {
                // Neighbours stay together: they come from the same source and
                // use the same constants.
                let middle = before + size / 2;
                before += size;
                (middle * count / total).min(count - 1)
            })
            .collect();
        let owners: HashMap<usize, usize> = module
            .get_functions()
            .zip(&functions)
            .map(|(function, part)| (function.as_value_ref() as usize, *part))
            .collect();
        let variables = module
            .get_globals()
            .map(|variable| {
                let mut part = None;
                for_each_user(variable.as_value_ref(), &mut |user| {
                    if let User::Function(user) = user {
                        let user = owners[&user];
                        part = Some(part.map_or(user, |part: usize| part.min(user)));
                    }
                });
                part.unwrap_or(0)
            })
            .collect();
        Some(Self {
            count,
            functions,
            variables,
        })
    }

    /// Lets the parts name what another part defines. The names stay out of
    /// the program's own exports.
    fn share(&self, module: &Module<'_>) {
        let definitions: Vec<(GlobalValue<'_>, usize)> = module
            .get_functions()
            .map(|function| function.as_global_value())
            .zip(self.functions.iter().copied())
            .chain(module.get_globals().zip(self.variables.iter().copied()))
            .collect();
        let owners: HashMap<usize, usize> = definitions
            .iter()
            .map(|(value, part)| (value.as_value_ref() as usize, *part))
            .collect();
        let used_elsewhere = |value: LLVMValueRef, part: usize| {
            let mut elsewhere = false;
            for_each_user(value, &mut |user| {
                let (User::Function(user) | User::Variable(user)) = user;
                elsewhere |= owners[&user] != part;
            });
            elsewhere
        };
        for (index, (value, part)) in definitions.into_iter().enumerate() {
            if !matches!(value.get_linkage(), Linkage::Internal | Linkage::Private)
                || !used_elsewhere(value.as_value_ref(), part)
            {
                continue;
            }
            if value.get_name().is_empty() {
                value.set_name(&format!("__doria_shared_{index}"));
            }
            value.set_linkage(Linkage::External);
            value.set_visibility(GlobalVisibility::Hidden);
        }
    }

    fn emit(&self, part: usize, bitcode: &[u8]) -> Result<Vec<u8>, BackendError> {
        let context = Context::create();
        let machine = host_target_machine()?;
        let failed = |error: inkwell::support::LLVMString| {
            backend_failure(format!("LLVM could not divide the program: {error}"))
        };
        let buffer = MemoryBuffer::create_from_memory_range_copy(bitcode, "program");
        let module = Module::parse_bitcode_from_buffer(&buffer, &context).map_err(failed)?;
        // A definition that another object emits serves optimization only, which
        // is over.
        for (function, owner) in module.get_functions().zip(&self.functions) {
            if *owner != part && function.count_basic_blocks() > 0 {
                function.set_linkage(Linkage::AvailableExternally);
            }
        }
        for (variable, owner) in module.get_globals().zip(&self.variables) {
            if *owner != part && variable.get_initializer().is_some() {
                variable.set_linkage(Linkage::AvailableExternally);
            }
        }
        module
            .run_passes("elim-avail-extern", &machine, PassBuilderOptions::create())
            .map_err(failed)?;
        object(&module, &machine)
    }
}

pub(super) fn instruction_count(function: FunctionValue<'_>) -> usize {
    function
        .get_basic_block_iter()
        .map(|block| block.get_instructions().count())
        .sum()
}

/// What refers to a function or variable, by address.
enum User {
    Function(usize),
    Variable(usize),
}

/// Visits every function and variable whose definition refers to `value`,
/// directly or through a constant.
fn for_each_user(value: LLVMValueRef, visit: &mut impl FnMut(User)) {
    // SAFETY: `value` belongs to a live module, and every use, user and parent
    // LLVM returns for it belongs to the same module.
    unsafe {
        let mut each = LLVMGetFirstUse(value);
        while !each.is_null() {
            let user = LLVMGetUser(each);
            if !LLVMIsAInstruction(user).is_null() {
                let function = LLVMGetBasicBlockParent(LLVMGetInstructionParent(user));
                visit(User::Function(function as usize));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen_llvm::optimized_module;

    /// Functions that each keep their own code and share two texts.
    fn program(functions: usize) -> crate::mir::Program {
        let mut source = String::new();
        for index in 0..functions {
            source.push_str(&format!(
                r#"
function work{index}(List<string> $names, int $size): int
{{
    let writable $total = $size;
    foreach ($names as string $name) {{
        let $line = "{{$name}} {{$total + {index}}} shared";
        if (String::contains($line, "other") && $total > 3) {{ return $line->byteLength; }}
        $total = ($total * {index} + $line->byteLength) % 1000003;
    }}
    return $total;
}}
"#
            ));
        }
        source.push_str("function main(): void\n{\n    writable List<string> $names = [\"a\"];\n    let writable $sum = 0;\n");
        for index in 0..functions {
            source.push_str(&format!(
                "    $sum = $sum + work{index}($names, $sum % 7) + work{index}($names, 2);\n"
            ));
        }
        source.push_str("    echo $sum;\n}\n");
        crate::lower_source_to_mir("parts.doria", source).unwrap()
    }

    fn objects(functions: usize) -> Vec<Vec<u8>> {
        let machine = host_target_machine().unwrap();
        let context = Context::create();
        let module = optimized_module(&context, &machine, &program(functions), None).unwrap();
        emit(&module, &machine).unwrap()
    }

    #[test]
    fn a_large_program_becomes_the_same_objects_every_time() {
        let first = objects(120);
        assert!(
            (2..=MAXIMUM_PARTS).contains(&first.len()),
            "{}",
            first.len()
        );
        assert!(first == objects(120));
    }

    #[test]
    fn a_small_program_stays_one_object() {
        assert_eq!(objects(1).len(), 1);
    }

    #[test]
    fn each_function_is_defined_by_one_part() {
        let machine = host_target_machine().unwrap();
        let context = Context::create();
        let module = optimized_module(&context, &machine, &program(120), None).unwrap();
        let parts = Parts::of(&module).unwrap();
        assert_eq!(parts.functions.len(), module.get_functions().count());
        assert_eq!(parts.variables.len(), module.get_globals().count());
        for part in 0..parts.count {
            let size: usize = module
                .get_functions()
                .zip(&parts.functions)
                .filter(|(_, owner)| **owner == part)
                .map(|(function, _)| instruction_count(function))
                .sum();
            assert!(size > 0, "part {part} of {} is empty", parts.count);
        }
    }
}
