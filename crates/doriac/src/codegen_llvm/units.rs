//! Compiles a release program as several LLVM modules on the machine's cores.
//!
//! The split depends only on the program, so every machine produces the same
//! object. Each unit defines its own functions and, for inlining, copies of
//! the small functions other units own. Unit 0 owns the program's data.

use inkwell::context::Context;
use inkwell::module::{Linkage, Module};
use inkwell::passes::PassBuilderOptions;
use inkwell::targets::{FileType, TargetMachine};
use inkwell::values::{AsValueRef, BasicValue, FunctionValue};
use inkwell::GlobalVisibility;

use super::{backend_failure, build_unit, host_target_machine, optimize_module};
use crate::backend::BackendError;
use crate::mir;
use crate::mir_validation;

/// Globals that say where code comes from. Only unit 0 holds their contents,
/// so moving a function changes no other unit.
const DESCRIPTIONS: [&str; 5] = [
    "__doria_callable_",
    "__doria_function_name_",
    "__doria_error_origin_",
    "__doria_source_path_",
    "__doria_source_text_",
];

/// Statements in one unit. Smaller units repeat more declarations and copies;
/// larger ones leave cores waiting for the last unit.
const UNIT_WEIGHT: usize = 1000;
/// The largest function other units receive a copy of.
const COPY_WEIGHT: usize = 16;
const MOST_UNITS: usize = 64;
/// The largest group of functions one unit holds together.
const GROUP_WEIGHT: usize = UNIT_WEIGHT / 4;

/// The functions one LLVM module defines.
pub(super) struct Unit {
    index: usize,
    /// The owning unit of each function. Empty for a whole program.
    owners: Vec<usize>,
    copied: Vec<bool>,
    private: Vec<bool>,
}

impl Unit {
    pub(super) fn whole() -> Self {
        Self {
            index: 0,
            owners: Vec::new(),
            copied: Vec::new(),
            private: Vec::new(),
        }
    }

    pub(super) fn owns_program_data(&self) -> bool {
        self.index == 0
    }

    /// Whether this unit holds the records other units' code refers to.
    pub(super) fn describes_program(&self) -> bool {
        !self.owners.is_empty() && self.owns_program_data()
    }

    pub(super) fn owns(&self, function: mir::FunctionId) -> bool {
        self.owners
            .get(function.0)
            .is_none_or(|owner| *owner == self.index)
    }

    /// Whether this unit defines `function`, which unit 0 owns.
    pub(super) fn uses(&self, function: FunctionValue<'_>) -> bool {
        self.owns_program_data() || is_used(function)
    }

    /// The small functions of other units that this unit's code calls, found
    /// as their definitions are added.
    pub(super) fn copies<'a, 'ctx>(
        &'a self,
        program: &'a mir::Program,
        functions: &'a [FunctionValue<'ctx>],
    ) -> impl Iterator<Item = &'a mir::Function> + use<'a, 'ctx> {
        let mut candidates = program
            .functions
            .iter()
            .filter(|function| !self.owns(function.id) && self.copied[function.id.0])
            .collect::<Vec<_>>();
        std::iter::from_fn(move || {
            let next = candidates
                .iter()
                .position(|function| is_used(functions[function.id.0]))?;
            Some(candidates.remove(next))
        })
    }

    /// The symbols every unit declares, before any function body adds its own.
    pub(super) fn shared_symbols(&self, module: &Module<'_>) -> SharedSymbols {
        if self.owners.is_empty() {
            return SharedSymbols::default();
        }
        SharedSymbols {
            data: module
                .get_globals()
                .map(|global| global.get_name().to_string_lossy().into_owned())
                .collect(),
        }
    }

    /// Gives symbols shared between units their owner. `functions` holds the
    /// program's functions; every other internal function belongs to unit 0.
    pub(super) fn assign_symbols(
        &self,
        module: &Module<'_>,
        functions: &[FunctionValue<'_>],
        shared: &SharedSymbols,
        machine: &TargetMachine,
    ) -> Result<(), BackendError> {
        if self.owners.is_empty() {
            return Ok(());
        }
        let owned = functions
            .iter()
            .enumerate()
            .filter(|(index, _)| self.owns(mir::FunctionId(*index)))
            .map(|(_, function)| function.as_value_ref() as usize)
            .collect::<crate::collections::HashSet<_>>();
        let private = functions
            .iter()
            .zip(&self.private)
            .filter(|(_, private)| **private)
            .map(|(function, _)| function.as_value_ref() as usize)
            .collect::<crate::collections::HashSet<_>>();
        let program = functions
            .iter()
            .map(|function| function.as_value_ref() as usize)
            .collect::<crate::collections::HashSet<_>>();
        for function in module.get_functions() {
            if function.get_linkage() != Linkage::Internal {
                continue;
            }
            let key = function.as_value_ref() as usize;
            let owns = if program.contains(&key) {
                owned.contains(&key)
            } else {
                self.owns_program_data()
            };
            let defined = function.count_basic_blocks() > 0;
            if private.contains(&key) {
                if owns {
                    continue;
                }
                if is_used(function) {
                    return Err(backend_failure(format!(
                        "LLVM unit {} refers to {}, which is private to another unit",
                        self.index,
                        function.get_name().to_string_lossy()
                    )));
                }
            }
            function.set_linkage(if owns || !defined {
                Linkage::External
            } else {
                Linkage::AvailableExternally
            });
            function
                .as_global_value()
                .set_visibility(GlobalVisibility::Hidden);
            // The linker drops a function every caller inlined.
            if owns && defined {
                let name = function.get_name().to_string_lossy();
                function
                    .as_global_value()
                    .set_section(Some(&format!(".text.{name}")));
            }
        }
        for global in module.get_globals() {
            if !matches!(global.get_linkage(), Linkage::Internal | Linkage::Private) {
                continue;
            }
            let name = global.get_name().to_string_lossy().into_owned();
            let describes_source = DESCRIPTIONS.iter().any(|prefix| name.starts_with(prefix));
            if !describes_source && !shared.data.contains(&name) {
                continue;
            }
            if self.owns_program_data() {
                global.set_linkage(Linkage::External);
                let kind = if global.is_constant() {
                    ".data.rel.ro"
                } else {
                    ".data"
                };
                global.set_section(Some(&format!("{kind}.{name}")));
            } else if describes_source {
                // SAFETY: a null initializer makes the global a declaration.
                unsafe {
                    inkwell::llvm_sys::core::LLVMSetInitializer(
                        global.as_value_ref(),
                        std::ptr::null_mut(),
                    );
                }
                global.set_linkage(Linkage::External);
            } else {
                global.set_linkage(Linkage::AvailableExternally);
            }
            global.set_visibility(GlobalVisibility::Hidden);
        }
        module
            .run_passes(
                "globaldce,strip-dead-prototypes",
                machine,
                PassBuilderOptions::create(),
            )
            .map_err(|error| backend_failure(format!("LLVM unit cleanup failed: {error}")))?;
        Ok(())
    }
}

fn is_used(function: FunctionValue<'_>) -> bool {
    function
        .as_global_value()
        .as_pointer_value()
        .get_first_use()
        .is_some()
}

#[derive(Default)]
pub(super) struct SharedSymbols {
    data: crate::collections::HashSet<String>,
}

fn weight(function: &mir::Function) -> usize {
    function
        .blocks
        .iter()
        .map(|block| block.statements.len() + 2)
        .sum()
}

/// The functions each unit must hold together, in source order of their first
/// functions. A function with one caller joins that caller, because LLVM
/// inlines such a function whatever its size. The functions furthest from
/// their outermost caller join first, while the group fits `GROUP_WEIGHT`.
fn groups(callers: &[Vec<usize>], weights: &[usize]) -> Vec<Vec<usize>> {
    let only_caller = |function: usize| match callers[function][..] {
        [caller] if caller != function => Some(caller),
        _ => None,
    };
    let mut callees = vec![Vec::new(); weights.len()];
    let mut order = Vec::new();
    for function in 0..weights.len() {
        match only_caller(function) {
            Some(caller) => callees[caller].push(function),
            None => order.push(function),
        }
    }
    // Callers before their only callees. Functions that only call each other
    // in a cycle are not reached and keep groups of their own.
    let mut next = 0;
    while next < order.len() {
        order.extend_from_slice(&callees[order[next]]);
        next += 1;
    }
    let mut members = (0..weights.len())
        .map(|function| vec![function])
        .collect::<Vec<_>>();
    let mut sizes = weights.to_vec();
    for function in order.into_iter().rev() {
        let Some(caller) = only_caller(function) else {
            continue;
        };
        if sizes[function] + sizes[caller] > GROUP_WEIGHT {
            continue;
        }
        sizes[caller] += sizes[function];
        let joining = std::mem::take(&mut members[function]);
        members[caller].extend(joining);
    }
    members.retain(|members| !members.is_empty());
    for members in &mut members {
        members.sort_unstable();
    }
    members.sort_unstable();
    members
}

/// The functions no code or data outside their own unit refers to. LLVM
/// inlines and simplifies these as it does in a whole program.
fn private_functions(
    program: &mir::Program,
    callers: &[Vec<usize>],
    owners: &[usize],
    copied: &[bool],
) -> Result<Vec<bool>, BackendError> {
    let mut private = callers
        .iter()
        .zip(owners)
        .zip(&program.functions)
        .map(|((callers, owner), function)| {
            function.closure.is_none()
                && !callers.is_empty()
                && callers
                    .iter()
                    .all(|caller| owners[*caller] == *owner && !copied[*caller])
        })
        .collect::<Vec<_>>();
    let interface_methods = program
        .interface_vtables
        .iter()
        .flat_map(|table| &table.methods);
    let virtual_methods = program
        .classes
        .iter()
        .flat_map(|class| &class.virtual_methods)
        .filter_map(|slot| slot.implementation.as_ref());
    for function in mir_validation::runtime_entries(program)?
        .iter()
        .chain(interface_methods)
        .chain(virtual_methods)
        .chain(&program.selected_entry)
        .chain(&program.c_entries)
    {
        private[function.0] = false;
    }
    Ok(private)
}

/// Splits the program into units of similar weight that keep each group whole.
fn split(program: &mir::Program) -> Result<Vec<Unit>, BackendError> {
    let weights = program.functions.iter().map(weight).collect::<Vec<_>>();
    let total = weights.iter().sum::<usize>();
    let count = (total / UNIT_WEIGHT).clamp(1, MOST_UNITS);
    // Units rely on ELF symbol visibility and section names. Other platforms
    // compile the program whole until the split is verified there.
    if count == 1 || !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Ok(vec![Unit::whole()]);
    }
    let mut before = 0;
    let mut callers = vec![Vec::new(); weights.len()];
    for (caller, callees) in mir_validation::call_graph(program)?.iter().enumerate() {
        for callee in callees {
            callers[*callee].push(caller);
        }
    }
    let mut owners = vec![0; weights.len()];
    for group in groups(&callers, &weights) {
        let owner = 1 + before * count / total;
        for function in group {
            owners[function] = owner;
            before += weights[function];
        }
    }
    let copied = weights
        .iter()
        .map(|weight| *weight <= COPY_WEIGHT)
        .collect::<Vec<_>>();
    let private = private_functions(program, &callers, &owners, &copied)?;
    Ok((0..=count)
        .map(|index| Unit {
            index,
            owners: owners.clone(),
            copied: copied.clone(),
            private: private.clone(),
        })
        .collect())
}

/// The objects of a validated release program, for one link.
pub(crate) fn compile(
    program: &mir::Program,
    metrics: Option<&mut mir_validation::OptimizationMetrics>,
) -> Result<Vec<Vec<u8>>, BackendError> {
    let facts = mir_validation::optimization_facts_with_metrics(program, metrics);
    let units = split(program)?;
    let objects = units
        .iter()
        .map(|_| std::sync::OnceLock::new())
        .collect::<Vec<_>>();
    crate::parallel::for_each(&units, |index, unit| {
        let compiled = compile_unit(program, &facts, unit);
        objects[index].set(compiled).expect("a unit compiles once");
    });
    objects
        .into_iter()
        .map(|object| object.into_inner().expect("every unit compiles"))
        .collect()
}

fn compile_unit(
    program: &mir::Program,
    facts: &mir_validation::OptimizationFacts,
    unit: &Unit,
) -> Result<Vec<u8>, BackendError> {
    let machine = host_target_machine()?;
    let context = Context::create();
    let module = build_unit(&context, &machine, program, facts, None, unit)?;
    optimize_module(&module, &machine)?;
    let object = machine
        .write_to_memory_buffer(&module, FileType::Object)
        .map_err(|error| backend_failure(format!("LLVM object emission failed: {error}")))?;
    Ok(object.as_slice().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(functions: usize) -> mir::Program {
        let functions = (0..functions)
            .map(|index| {
                format!(
                    "function f{index}(int $n): int {{ if ($n < {index}) {{ return $n; }} \
                     return f{}($n - 1) + {index}; }}\n",
                    (index + 1) % functions
                )
            })
            .collect::<String>();
        let source = format!("{functions}function main(): void {{ echo \"{{f0(9)}}\"; }}\n");
        crate::lower_source_to_mir("units.doria", source).unwrap()
    }

    #[test]
    fn every_function_has_one_owner_and_units_keep_source_order() {
        let program = program(700);
        let units = split(&program).unwrap();
        if units.len() == 1 {
            return; // This platform compiles programs whole.
        }
        let owner = |function: &mir::Function| {
            let mut owners = units.iter().filter(|unit| unit.owns(function.id));
            let owner = owners.next().expect("an owner").index;
            assert!(owners.next().is_none());
            assert_ne!(owner, 0, "unit 0 holds the program's data");
            owner
        };
        assert!(program.functions.iter().map(owner).is_sorted());
    }

    #[test]
    fn a_function_shares_the_unit_of_its_only_caller() {
        let pairs = 0..200;
        let outer = pairs
            .clone()
            .map(|index| {
                format!(
                    "function outer{index}(int $n): int {{ \
                     return inner{index}($n) + common($n); }}\n"
                )
            })
            .collect::<String>();
        let inner = pairs
            .clone()
            .map(|index| {
                format!(
                    "function inner{index}(int $n): int {{ if ($n < {index}) {{ return $n; }} \
                     return common($n - {index}) * 3; }}\n"
                )
            })
            .collect::<String>();
        let calls = pairs
            .clone()
            .map(|index| format!("echo \"{{outer{index}(9)}}\";"))
            .collect::<String>();
        let source = format!(
            "{outer}{inner}function common(int $n): int {{ return $n + 1; }}\n\
             function main(): void {{ {calls} }}\n"
        );
        let program = crate::lower_source_to_mir("units.doria", source).unwrap();
        let units = split(&program).unwrap();
        if units.len() == 1 {
            return; // This platform compiles programs whole.
        }
        assert!(units.len() > 2);
        let owner = |name: String| {
            let function = program
                .functions
                .iter()
                .find(|function| program.diagnostic_callable_name(function) == name)
                .expect("the function");
            units.iter().position(|unit| unit.owns(function.id))
        };
        for index in pairs {
            assert_eq!(
                owner(format!("outer{index}")),
                owner(format!("inner{index}"))
            );
        }
    }

    #[test]
    fn a_split_program_compiles_to_the_same_objects_each_time() {
        let program = program(700);
        let objects = compile(&program, None).unwrap();
        assert_eq!(objects.len(), split(&program).unwrap().len());
        for _ in 0..2 {
            assert!(objects == compile(&program, None).unwrap());
        }
    }

    #[test]
    fn a_small_program_is_one_object() {
        assert_eq!(compile(&program(3), None).unwrap().len(), 1);
    }
}
