//! Optimizes a program in units, on every available core.
//!
//! LLVM optimizes one module on one core, however many functions it has. A
//! program is therefore divided into units that LLVM optimizes one by one.
//! [`plan`] decides which functions form a unit, so that LLVM still sees what
//! it would use of the rest of the program:
//!
//! - functions that only one other uses are in that one's unit;
//! - a unit starts after the units whose functions it uses, and receives the
//!   optimized bodies of the small ones and what LLVM found out about the
//!   others;
//! - data that several units name has one definition, and each unit knows
//!   what it holds.
//!
//! The linker joins the units, and leaves out functions that every caller
//! took in.
//!
//! LLVM's work on a unit depends on the module it starts from and on nothing
//! else. Where results are saved, a unit whose module an earlier build of the
//! program optimized as well is taken from there. Every module is still made
//! from the validated program, and checked, in every build.

mod entries;
mod names;
mod plan;
mod survey;
mod unchanged;

use std::hash::Hasher as _;
use std::sync::OnceLock;

use inkwell::comdat::ComdatSelectionKind;
use inkwell::context::Context;
use inkwell::memory_buffer::MemoryBuffer;
use inkwell::module::{Linkage, Module};
use inkwell::passes::PassBuilderOptions;
use inkwell::targets::TargetMachine;
use inkwell::values::{AsValueRef, GlobalValue};
use inkwell::GlobalVisibility;
use siphasher::sip128::{Hasher128, SipHasher13};

use super::declarations::{Data, Declarations, Item, Source};
use super::machine_code::{self, for_each_user, instruction_count, User};
use super::{backend_failure, empty_module, host_target_machine, inlining};
use crate::backend::BackendError;
use crate::collections::{HashMap, HashSet};
use crate::saved_results::key::Key;
use crate::saved_results::{self, Home, SavedResults, SavedResultsFolders};
use entries::Entry;
use names::Names;
use plan::{Plan, Unit};
use survey::Surveyed;
use unchanged::Unchanged;

/// The largest optimized body, in instructions, that other units receive.
/// LLVM's own limit for taking a body into its callers is about half of it.
const IMPORTED_INSTRUCTIONS: usize = 100;

/// What one unit leaves behind.
#[derive(serde::Serialize, serde::Deserialize)]
struct Finished {
    object: Vec<u8>,
    exported: Option<Exported>,
}

/// What other units receive of a unit.
#[derive(serde::Serialize, serde::Deserialize)]
struct Exported {
    bitcode: Vec<u8>,
    digest: Key,
    /// The functions of other units that the bodies in it use.
    uses: Vec<String>,
}

/// Makes a machine for the platform that a program is compiled for. LLVM lets
/// one thread at a time use a machine, so each unit has its own.
type Target<'a> = &'a (dyn Fn() -> Result<TargetMachine, BackendError> + Sync);

/// The objects of a program, which the linker joins into one executable.
pub(super) fn compile(
    source: Source<'_>,
    saved: Option<&SavedResultsFolders>,
) -> Result<Vec<Vec<u8>>, BackendError> {
    compile_for(source, &host_target_machine, saved)
}

fn compile_for(
    source: Source<'_>,
    target: Target<'_>,
    saved: Option<&SavedResultsFolders>,
) -> Result<Vec<Vec<u8>>, BackendError> {
    let machine = target()?;
    let saved = saved.and_then(|folders| {
        let context = saved_context(&machine)?;
        Some(SavedResults::open(folders, "optimized", &context))
    });
    let names = Names::new(source.program);
    let unchanged = (saved.as_ref()).map(|saved| Unchanged::new(source, &names, saved));
    let surveyed = survey::survey(source, target, &names, unchanged.as_ref())?;
    let plan = plan::plan(&surveyed);
    let dependencies = (plan.units.iter())
        .map(|unit| unit.dependencies.clone())
        // The data all units share needs no other unit.
        .chain([Vec::new()])
        .collect::<Vec<_>>();
    let used = (dependencies.iter().flatten()).collect::<HashSet<_>>();
    let work = |index: usize, finished: &[OnceLock<Finished>]| match plan.units.get(index) {
        Some(unit) => Compilation {
            source,
            target,
            names: &names,
            plan: &plan,
            surveyed: &surveyed,
            finished,
            saved: saved.as_ref(),
            unchanged: unchanged.as_ref(),
        }
        .unit(unit, used.contains(&index)),
        None => {
            let machine = target()?;
            let object = shared_data(source, &machine, &names, &plan, &surveyed, saved.as_ref())?;
            Ok(Finished {
                object,
                exported: None,
            })
        }
    };
    let finished = crate::parallel::ordered::map_after(&dependencies, work)?;
    if let Some(saved) = saved {
        saved.finish();
    }
    Ok(finished.into_iter().map(|unit| unit.object).collect())
}

struct Compilation<'a> {
    source: Source<'a>,
    target: Target<'a>,
    names: &'a Names,
    plan: &'a Plan,
    finished: &'a [OnceLock<Finished>],
    surveyed: &'a [Surveyed],
    saved: Option<&'a SavedResults>,
    unchanged: Option<&'a Unchanged<'a>>,
}

impl Compilation<'_> {
    fn unit(&self, unit: &Unit, used: bool) -> Result<Finished, BackendError> {
        let received = self.received(unit)?;
        let digests = || (received.iter()).map(|(_, exported)| exported.digest);
        let home = (unit.members.iter())
            .map(|member| self.surveyed[member.place].home)
            .max()
            .unwrap_or_default();
        // What the unit is made from leads to the key of its module.
        let made_from = (self.unchanged)
            .and_then(|unchanged| unchanged.unit(unit, self.surveyed, used, digests()));
        let known =
            (self.saved.zip(made_from)).and_then(|(saved, key)| saved.find::<Key>(home, key));
        if let (Some(key), false) = (known, cfg!(debug_assertions)) {
            if let Some(finished) = self.saved.and_then(|saved| saved.find(home, key)) {
                return Ok(finished);
            }
        }
        let machine = (self.target)()?;
        let context = Context::create();
        let module = empty_module(&context, &machine, None);
        let entries = self.lower(unit, &context, &module, &machine)?;
        let key = (self.saved).map(|saved| (saved, key_of(&module, used, digests())));
        if let Some((saved, key)) = key {
            match known {
                Some(known) => debug_assert_eq!(known, key, "a saved unit does not fit"),
                None => {
                    if let Some(made_from) = made_from {
                        saved.save(home, made_from, &key);
                    }
                }
            }
        }
        if let Some(finished) = key.and_then(|(saved, key)| saved.find(home, key)) {
            return Ok(finished);
        }
        let module = import(&context, module, &received)?;
        super::simplify_module(&module, &machine)?;
        for entry in entries {
            entry.share(&context, &module);
        }
        let exported = match used {
            true => Some(self.export(&module, &machine)?),
            false => None,
        };
        for function in module.get_functions() {
            if function.count_basic_blocks() > 0 {
                place(&module, function.as_global_value(), ".text");
            }
        }
        super::finish_module(&module, &machine)?;
        let finished = Finished {
            object: machine_code::object(&module, &machine)?,
            exported,
        };
        if let Some((saved, key)) = key {
            saved.save(home, key, &finished);
        }
        Ok(finished)
    }

    /// Lowers the functions of `unit`, and gives everything the module names
    /// the linkage that fits who defines it.
    fn lower<'ctx>(
        &self,
        unit: &Unit,
        context: &'ctx Context,
        module: &Module<'ctx>,
        machine: &TargetMachine,
    ) -> Result<Vec<Entry>, BackendError> {
        let target_data = machine.get_target_data();
        let declarations = Declarations::new(context, module, &target_data, self.source, false);
        for member in &unit.members {
            declarations.define(member.item)?;
            if member.separate {
                inlining::keep_separate(declarations.item(member.item)?);
            }
        }
        self.names.apply(&declarations, module);
        let members = (unit.members.iter())
            .map(|member| (member.item, member))
            .collect::<HashMap<_, _>>();
        let mut entries = Vec::new();
        for (item, function) in declarations.items() {
            match members.get(&item) {
                _ if item == Item::ProcessMain => {}
                Some(member) if !member.shared => function.set_linkage(Linkage::Internal),
                Some(member) if member.called => {
                    entries.push(entries::split(context, module, function)?);
                }
                Some(_) => define_hidden(function.as_global_value()),
                None => declare_only(function.as_global_value()),
            }
        }
        for (data, global) in declarations.data() {
            if unit.own_data.contains(&data) {
                // Its address can matter, so no other unit gets a copy.
                global.set_linkage(Linkage::Internal);
            } else if global.is_constant() && !data.describes_source() {
                global.set_linkage(Linkage::AvailableExternally);
                global.set_visibility(GlobalVisibility::Hidden);
            } else {
                leave_out_contents(global);
                declare_only(global);
            }
        }
        module.verify().map_err(|error| {
            backend_failure(format!("LLVM verification failed for a unit: {error}"))
        })?;
        Ok(entries)
    }

    /// What earlier units export of the functions that `unit` uses, and of
    /// those that the exported bodies use.
    fn received(&self, unit: &Unit) -> Result<Vec<(usize, &Exported)>, BackendError> {
        let mut waiting = unit.dependencies.clone();
        let mut received = HashMap::default();
        while let Some(earlier) = waiting.pop() {
            if received.contains_key(&earlier) {
                continue;
            }
            let exported = self.exported(earlier)?;
            received.insert(earlier, exported);
            // A unit uses a later one only where the uses form a cycle.
            let uses = exported
                .uses
                .iter()
                .filter_map(|name| self.plan.owners.get(entries::function_name(name)));
            waiting.extend(uses.copied().filter(|owner| *owner < earlier));
        }
        let mut received = received.into_iter().collect::<Vec<_>>();
        received.sort_unstable_by_key(|(unit, _)| *unit);
        Ok(received)
    }

    fn exported(&self, unit: usize) -> Result<&Exported, BackendError> {
        (self.finished[unit].get())
            .and_then(|finished| finished.exported.as_ref())
            .ok_or_else(|| backend_failure("a unit needs one that has not been optimized"))
    }

    /// What other units receive of `module`: the bodies of small functions,
    /// and the declarations of the others with what LLVM found out about them.
    fn export(
        &self,
        module: &Module<'_>,
        machine: &TargetMachine,
    ) -> Result<Exported, BackendError> {
        let failed = |error: inkwell::support::LLVMString| {
            backend_failure(format!("LLVM could not share a unit: {error}"))
        };
        let copy = module.clone();
        let private = names_private(&copy);
        let mut contents = Vec::new();
        for function in copy.get_functions() {
            if function.get_linkage() != Linkage::External || function.count_basic_blocks() == 0 {
                continue;
            }
            if instruction_count(function) > IMPORTED_INSTRUCTIONS
                || private.contains(&(function.as_value_ref() as usize))
            {
                function.set_linkage(Linkage::AvailableExternally);
            }
        }
        // The pass below would also take the contents of constants.
        for global in copy.get_globals() {
            if global.get_linkage() == Linkage::AvailableExternally {
                global.set_linkage(Linkage::External);
                contents.push(global);
            }
        }
        let run = |passes: &str| {
            (copy.run_passes(passes, machine, PassBuilderOptions::create())).map_err(failed)
        };
        run("elim-avail-extern")?;
        for global in contents {
            global.set_linkage(Linkage::AvailableExternally);
        }
        run("globaldce")?;
        let uses = (copy.get_functions())
            .filter(|function| function.count_basic_blocks() == 0)
            .filter_map(|function| Some(function.get_name().to_str().ok()?.to_string()))
            .filter(|name| self.plan.owners.contains_key(entries::function_name(name)))
            .collect();
        let bitcode = copy.write_bitcode_to_memory().as_slice().to_vec();
        Ok(Exported {
            digest: digest([&bitcode[..]]),
            bitcode,
            uses,
        })
    }
}

/// Adds `received` to `module`.
fn import<'ctx>(
    context: &'ctx Context,
    module: Module<'ctx>,
    received: &[(usize, &Exported)],
) -> Result<Module<'ctx>, BackendError> {
    let failed = |error: inkwell::support::LLVMString| {
        backend_failure(format!("LLVM could not join the units: {error}"))
    };
    // LLVM keeps the declarations that come first, and those of the other
    // units say what it found out about the functions.
    let mut joined = None::<Module<'ctx>>;
    for (_, exported) in received {
        let buffer = MemoryBuffer::create_from_memory_range_copy(&exported.bitcode, "unit");
        let earlier = Module::parse_bitcode_from_buffer(&buffer, context).map_err(failed)?;
        match &joined {
            Some(joined) => joined.link_in_module(earlier).map_err(failed)?,
            None => joined = Some(earlier),
        }
    }
    let Some(joined) = joined else {
        return Ok(module);
    };
    // They stay the definitions of the units they come from. This is said
    // only now, because LLVM joins no such body before something uses it.
    for function in joined.get_functions() {
        if function.count_basic_blocks() > 0 {
            function.set_linkage(Linkage::AvailableExternally);
        }
    }
    joined.link_in_module(module).map_err(failed)?;
    Ok(joined)
}

/// Everything that LLVM's work on any module depends on besides the module:
/// this compiler, which holds the passes and settings, the LLVM it uses, and
/// the target and processor it compiles for.
fn saved_context(machine: &TargetMachine) -> Option<Vec<u8>> {
    let mut context = saved_results::compiler_identity()?;
    // An LLVM linked into the compiler is part of its identity.
    #[cfg(llvm_opened_on_first_use)]
    context.extend(super::library::identity()?);
    context.extend_from_slice(machine.get_triple().as_str().to_bytes_with_nul());
    context.extend_from_slice(machine.get_cpu().to_bytes_with_nul());
    context.extend_from_slice(machine.get_feature_string().to_bytes_with_nul());
    Some(context)
}

/// The key of LLVM's work on `module`, which receives the exports with the
/// digests `received`. `used` says whether it exports something itself.
fn key_of(module: &Module<'_>, used: bool, received: impl Iterator<Item = Key>) -> Key {
    let received = received
        .flat_map(|digest| digest.0)
        .flat_map(u64::to_le_bytes)
        .collect::<Vec<_>>();
    let module = module.write_bitcode_to_memory();
    digest([&[u8::from(used)][..], &received, module.as_slice()])
}

/// Identifies `parts`.
fn digest<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Key {
    let mut hasher = SipHasher13::new();
    for part in parts {
        hasher.write_usize(part.len());
        hasher.write(part);
    }
    hasher.finish128().into()
}

/// The functions whose bodies name something that has to stay the only one
/// of its kind: a function of the unit, or data that it keeps to itself.
fn names_private(module: &Module<'_>) -> HashSet<usize> {
    let functions = (module.get_functions()).map(|function| function.as_global_value());
    let mut waiting = functions
        .chain(module.get_globals())
        .filter(|value| {
            let linkage = value.get_linkage();
            linkage == Linkage::Internal || linkage == Linkage::Private && !value.is_constant()
        })
        .map(|value| value.as_value_ref() as usize)
        .collect::<Vec<_>>();
    let (mut found, mut visited) = (HashSet::default(), HashSet::default());
    while let Some(value) = waiting.pop() {
        if !visited.insert(value) {
            continue;
        }
        for_each_user(value as _, &mut |user| match user {
            User::Caller(function) | User::Function(function) => {
                found.insert(function);
            }
            User::Variable(variable) => waiting.push(variable),
        });
    }
    found
}

/// The object with the data that more than one unit names, and with what
/// describes the source.
fn shared_data(
    source: Source<'_>,
    machine: &TargetMachine,
    names: &Names,
    plan: &Plan,
    surveyed: &[Surveyed],
    saved: Option<&SavedResults>,
) -> Result<Vec<u8>, BackendError> {
    let context = Context::create();
    let module = empty_module(&context, machine, None);
    let target_data = machine.get_target_data();
    let declarations = Declarations::new(&context, &module, &target_data, source, true);
    for item in surveyed {
        if let (Item::Function(id), Some(sites)) = (item.item, &item.active_sites) {
            declarations.set_active_sites(super::function_in(source.program, id)?, sites.clone());
        }
    }
    for data in &plan.shared_data {
        declarations.name_data(*data)?;
    }
    names.apply(&declarations, &module);
    for (_, function) in declarations.items() {
        declare_only(function.as_global_value());
    }
    let shared = plan.shared_data.iter().copied().collect::<HashSet<Data>>();
    for (data, global) in declarations.data() {
        if shared.contains(&data) {
            let section = match global.is_constant() {
                true => ".data.rel.ro",
                false => ".data",
            };
            define_hidden(global);
            place(&module, global, section);
        }
    }
    module.verify().map_err(|error| {
        backend_failure(format!("LLVM verification failed for shared data: {error}"))
    })?;
    let key = saved.map(|saved| (saved, key_of(&module, false, std::iter::empty())));
    if let Some(object) = key.and_then(|(saved, key)| saved.find(Home::Project, key)) {
        return Ok(object);
    }
    let object = machine_code::object(&module, machine)?;
    if let Some((saved, key)) = key {
        saved.save(Home::Project, key, &object);
    }
    Ok(object)
}

/// Makes `value` the definition that other units use. It stays out of the
/// program's own exports.
fn define_hidden(value: GlobalValue<'_>) {
    value.set_linkage(Linkage::External);
    value.set_visibility(GlobalVisibility::Hidden);
}

/// Puts `value` where the linker can leave it out, if it is a definition that
/// other units use. This concerns the object of the module and nothing that
/// another unit receives of it.
fn place(module: &Module<'_>, value: GlobalValue<'_>, section: &str) {
    if value.get_linkage() != Linkage::External
        || value.get_visibility() != GlobalVisibility::Hidden
    {
        return;
    }
    let name = value.get_name().to_string_lossy();
    let triple = module.get_triple();
    let triple = triple.as_str().to_string_lossy();
    if triple.contains("windows") {
        let comdat = module.get_or_insert_comdat(&name);
        comdat.set_selection_kind(ComdatSelectionKind::NoDuplicates);
        value.set_comdat(comdat);
    } else if !triple.contains("apple") {
        value.set_section(Some(&format!("{section}.{name}")));
    }
}

/// Leaves the definition of `value` to another unit.
fn declare_only(value: GlobalValue<'_>) {
    value.set_linkage(Linkage::External);
    value.set_visibility(GlobalVisibility::Hidden);
}

fn leave_out_contents(global: GlobalValue<'_>) {
    // SAFETY: a variable without an initializer is a declaration.
    unsafe {
        inkwell::llvm_sys::core::LLVMSetInitializer(global.as_value_ref(), std::ptr::null_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::super::mir_validation;
    use super::*;
    use crate::native_types::NativeTypes;
    use crate::parallel::tests::without_threads;
    use inkwell::targets::TargetTriple;

    /// Functions that each keep their own code and share two texts.
    fn source(functions: usize) -> String {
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
        source
    }

    fn program(source: String) -> crate::mir::Program {
        crate::lower_source_to_mir("units.doria", source).unwrap()
    }

    fn with_source<T>(program: &crate::mir::Program, run: impl FnOnce(Source<'_>) -> T) -> T {
        run(Source {
            program,
            facts: &mir_validation::optimization_facts_with_metrics(program, None),
            types: &NativeTypes::new(program),
            companion: None,
        })
    }

    #[test]
    fn the_objects_do_not_depend_on_threads() {
        with_source(&program(source(40)), |source| {
            let objects = compile(source, None).unwrap();
            assert!(objects.len() > 20, "{}", objects.len());
            assert!(objects == without_threads(|| compile(source, None)).unwrap());
        });
    }

    #[test]
    fn every_platform_receives_its_objects() {
        with_source(&program(source(40)), |source| {
            let host = compile(source, None).unwrap();
            let triple = TargetMachine::get_default_triple();
            let triple = triple.as_str().to_string_lossy();
            let architecture = triple.split('-').next().unwrap();
            for system in ["pc-windows-msvc", "apple-macosx11.0.0", "unknown-linux-gnu"] {
                let triple = TargetTriple::create(&format!("{architecture}-{system}"));
                let machine = || crate::codegen_llvm::target_machine(&triple);
                let objects = compile_for(source, &machine, None).unwrap();
                assert_eq!(objects.len(), host.len(), "{system}");
            }
        });
    }

    #[test]
    fn a_change_in_one_function_leaves_the_other_units_alone() {
        let before = source(40);
        let place = before.find("function work7(").unwrap();
        let (start, end) = before.split_at(place);
        let after = format!("{start}{}", end.replacen("1000003", "1000033", 1));
        let compile = |text| with_source(&program(text), |source| compile(source, None).unwrap());
        let (before, after) = (compile(before), compile(after));
        assert_eq!(before.len(), after.len());
        let changed = (before.iter().zip(&after)).filter(|(before, after)| before != after);
        // The function's own unit, and the text of the source.
        assert_eq!(changed.count(), 2);
    }

    #[test]
    fn a_function_before_the_others_leaves_their_units_alone() {
        let before = source(40);
        let after = format!(
            "function added(int $size): int\n{{\n    return $size * 3;\n}}\n{}",
            before.replacen("$sum % 7", "added($sum)", 1)
        );
        let compile = |text| with_source(&program(text), |source| compile(source, None).unwrap());
        let (before, after) = (compile(before), compile(after));
        let changed = after.iter().filter(|object| !before.contains(object));
        // The unit of `main`, which takes in the function, the process entry,
        // which passes the length of the source, and the source itself.
        assert_eq!(changed.count(), 3);
    }

    /// The items whose keys the edits from `before` to `after` change, and
    /// those that no key covers. Both builds share their saved results.
    fn changed_items(before: &str, after: &str) -> Vec<String> {
        let test = std::thread::current().id();
        let directory = format!("doriac-changed-items-{}-{test:?}", std::process::id());
        let directory = std::env::temp_dir().join(directory);
        std::fs::create_dir_all(&directory).unwrap();
        let keys = |text: &str| {
            with_source(&program(text.to_string()), |source| {
                let saved =
                    SavedResults::open(&saved_results::folder(directory.clone()), "optimized", b"");
                let names = Names::new(source.program);
                let unchanged = Unchanged::new(source, &names, &saved);
                let target = &host_target_machine;
                let surveyed = survey::survey(source, target, &names, Some(&unchanged)).unwrap();
                saved.finish();
                (surveyed.into_iter())
                    .map(|item| (item.symbol, item.key))
                    .collect::<HashMap<_, _>>()
            })
        };
        let (before, after) = (keys(before), keys(after));
        std::fs::remove_dir_all(&directory).unwrap();
        let mut changed = (after.into_iter())
            .filter(|(symbol, key)| key.is_none() || before.get(symbol) != Some(key))
            .map(|(symbol, _)| symbol)
            .collect::<Vec<_>>();
        changed.sort_unstable();
        changed
    }

    #[test]
    fn an_edit_changes_the_keys_of_what_it_reaches() {
        let before = format!(
            "class Counter\n{{\n    writable int $count = 0;\n    writable function add(int $size): void\n    {{\n        $this->count += $size;\n    }}\n}}\n\nfunction counted(int $size): int\n{{\n    let writable $counter = new Counter();\n    $counter->add($size);\n    return $counter->count;\n}}\n{}",
            source(8).replacen("$sum % 7", "counted($sum)", 1)
        );
        assert_eq!(changed_items(&before, &before), ["main"]);
        // A number in a function.
        let place = before.find("function work3(").unwrap();
        let (start, end) = before.split_at(place);
        let after = format!("{start}{}", end.replacen("1000003", "1000033", 1));
        assert_eq!(changed_items(&before, &after), ["doria.fn.work3", "main"]);
        // Lines and a function before all others, which changes the numbers
        // and positions of the rest.
        let after = format!(
            "\n\nfunction added(int $size): int\n{{\n    return $size * 3;\n}}\n{}",
            before.replacen("$sum = 0;", "$sum = added(0);", 1)
        );
        assert_eq!(
            changed_items(&before, &after),
            ["doria.fn.added", "doria.fn.main", "main"]
        );
        // The name of a function that another one calls.
        let after = before.replace("counted(", "tallied(");
        assert_eq!(
            changed_items(&before, &after),
            ["doria.fn.main", "doria.fn.tallied", "main"]
        );
        // The layout of a class.
        let after = before.replacen(
            "writable int $count",
            "writable int $step = 2;\n    writable int $count",
            1,
        );
        let changed = changed_items(&before, &after);
        assert!(
            changed.contains(&"doria.fn.counted".to_string()),
            "{changed:?}"
        );
        assert!(
            !changed
                .iter()
                .any(|symbol| symbol.starts_with("doria.fn.work")),
            "{changed:?}"
        );
    }

    #[test]
    fn a_new_type_behind_a_view_changes_the_keys_of_what_reads_the_view() {
        let shapes = r#"
interface Shape { function area(): int; }
class Square implements Shape
{
    function __construct(int $side) {}
    function area(): int { return $this->side; }
}
function areaOf(?Shape $shape): int
{
    let $area = $shape?->area();
    return $area ?? 0;
}
"#;
        let used = "?Shape $shape = new Square(2); echo areaOf($shape); echo $sum;";
        let before = format!("{shapes}{}", source(8).replacen("echo $sum;", used, 1));
        let class = "class Dot implements Shape { function area(): int { return 0; } }\n";
        let used = "echo areaOf($shape); echo areaOf(new Dot());";
        let after = before.replacen("echo areaOf($shape);", used, 1);
        let changed = changed_items(&before, &format!("{after}{class}"));
        assert!(changed.contains(&"doria.fn.areaOf".to_string()));
        assert!(!(changed.iter()).any(|symbol| symbol.starts_with("doria.fn.work")));
    }
}
