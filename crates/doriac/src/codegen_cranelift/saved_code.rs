//! Machine code that an earlier build of the program made.
//!
//! The numbers of a module change with every edit, so saved code names what
//! it refers to: a function of the program by its place among the functions
//! the key covers, everything else that the module declares by its symbol.

use cranelift_codegen::binemit::Reloc;
use cranelift_codegen::ir::{KnownSymbol, LibCall};
use cranelift_module::{DataId, FuncId, FuncOrDataId, Linkage, ModuleReloc, ModuleRelocTarget};

use super::parallel::{
    Added, AddedData, AddedFunction, CompiledFunction, Contents, SavedBodies, Shared, DATA,
    FUNCTIONS,
};
use super::{DeclaredNativeItems, NativeBody};
use crate::collections::HashMap;
use crate::mir;
use crate::mir_validation::OptimizationFacts;
use crate::saved_results::declarations::{Program, Table};
use crate::saved_results::key::{Key, Mentions};
use crate::saved_results::{Home, SavedResults};

pub(super) struct SavedCode<'a> {
    results: &'a SavedResults,
    /// The digest of what every function depends on besides the program: the
    /// compiler, the target and the options.
    context: Key,
    program: Program<'a>,
    facts: &'a OptimizationFacts,
    declarations: &'a DeclaredNativeItems<'a>,
    functions: HashMap<FuncId, mir::FunctionId>,
    c_entries: HashMap<FuncId, mir::FunctionId>,
    first_origin: usize,
}

pub(super) struct CodeKey {
    id: FuncId,
    key: Key,
    home: Home,
    mentions: Mentions,
}

/// Which function of the program is meant.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
enum Place {
    /// By its place in the list of what the compiled function names.
    Named(u32),
    /// By its identity, for a function that only a declaration names, as a
    /// class names its destructor.
    Reached(Key),
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Target {
    Callable(Place),
    CEntry(Place),
    Origin(u32),
    Function(String),
    Data(String),
    AddedFunction(u32),
    AddedData(u32),
    LibCall(LibCall),
    KnownSymbol(KnownSymbol),
    Inside(u32),
}

#[derive(serde::Serialize, serde::Deserialize)]
enum SavedContents {
    Imported {
        writable: bool,
    },
    Bytes {
        bytes: Box<[u8]>,
        alignment: Option<u64>,
    },
    Callable(Place),
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Entry<F> {
    alignment: u64,
    bytes: Vec<u8>,
    relocations: Vec<(u32, Reloc, i64, Target)>,
    functions: F,
    /// The name of data that names a callable follows from the callable.
    data: Vec<(Option<String>, Linkage, SavedContents)>,
}

/// The key of `body` in `program`, and what the key covers. Some code is
/// never saved, because it reads declarations that nothing names.
pub(super) fn key(
    program: &Program<'_>,
    facts: &OptimizationFacts,
    body: &NativeBody<'_>,
) -> Option<(Key, Mentions)> {
    // A drop function is made from the declaration of what it drops.
    let dropped = match body {
        NativeBody::Function(function) => {
            return Some(program.key(function, &facts.functions[function.id.0]))
        }
        NativeBody::ClassDrop(class) => Table::Classes.row(class.0),
        NativeBody::CollectionDrop(collection) => Table::CollectionTypes.row(collection.0),
        NativeBody::ClosureDrop(closure) => Table::ClosureDescriptors.row(closure.id.0),
        NativeBody::IoError(_) => return Some(program.key_of_standard_errors()),
        NativeBody::BorrowReader(..)
        | NativeBody::CEntry(_)
        | NativeBody::StreamCallback(_)
        | NativeBody::ProcessMain(..) => return None,
    };
    Some(program.key_of_declaration(dropped))
}

impl<'a> SavedCode<'a> {
    pub(super) fn new(
        results: &'a SavedResults,
        program: &'a mir::Program,
        context: &[u8],
        facts: &'a OptimizationFacts,
        declarations: &'a DeclaredNativeItems<'a>,
        c_entries: &[(mir::FunctionId, FuncId)],
    ) -> Self {
        Self {
            results,
            context: crate::saved_results::digest(context),
            program: Program::new(
                program,
                &declarations.types.identities,
                results.homes(program),
            ),
            facts,
            declarations,
            functions: (declarations.function_ids.iter().enumerate())
                .filter_map(|(index, id)| Some(((*id)?, mir::FunctionId(index))))
                .collect(),
            c_entries: c_entries
                .iter()
                .map(|&(function, id)| (id, function))
                .collect(),
            first_origin: program.statics.len() + program.interface_vtables.len(),
        }
    }

    /// Where to find `function` again, unless the key says nothing about it.
    fn place(&self, key: &CodeKey, function: mir::FunctionId) -> Option<Place> {
        let named = key.mentions.place_of_function(function);
        named.map(Place::Named).or_else(|| {
            (self.program.covers(&key.mentions, function))
                .then(|| Place::Reached(self.program.identity(function)))
        })
    }

    fn function_at(&self, key: &CodeKey, place: Place) -> Option<mir::FunctionId> {
        match place {
            Place::Named(place) => key.mentions.function_at(place),
            Place::Reached(identity) => self.program.function(identity),
        }
    }

    /// What `target` refers to, unless the key says nothing about it.
    fn name(
        &self,
        key: &CodeKey,
        target: &ModuleRelocTarget,
        shared: Shared<'_>,
    ) -> Option<Target> {
        Some(match target {
            ModuleRelocTarget::User { namespace, index } if *namespace == FUNCTIONS => {
                if let Some(added) = (*index as usize).checked_sub(shared.functions) {
                    return Some(Target::AddedFunction(added as u32));
                }
                let id = FuncId::from_u32(*index);
                if let Some(function) = self.functions.get(&id) {
                    Target::Callable(self.place(key, *function)?)
                } else if let Some(function) = self.c_entries.get(&id) {
                    Target::CEntry(self.place(key, *function)?)
                } else {
                    Target::Function(shared.declarations.get_function_decl(id).name.clone()?)
                }
            }
            ModuleRelocTarget::User { index, .. } => {
                if let Some(added) = (*index as usize).checked_sub(shared.data) {
                    return Some(Target::AddedData(added as u32));
                }
                let id = DataId::from_u32(*index);
                let origins = self.declarations.static_ids.get(self.first_origin..)?;
                match origins.binary_search(&id) {
                    Ok(origin) => {
                        Target::Origin((key.mentions).place_of_origin(mir::ErrorOriginId(origin))?)
                    }
                    Err(_) => Target::Data(shared.declarations.get_data_decl(id).name.clone()?),
                }
            }
            ModuleRelocTarget::LibCall(call) => Target::LibCall(*call),
            ModuleRelocTarget::KnownSymbol(symbol) => Target::KnownSymbol(*symbol),
            ModuleRelocTarget::FunctionOffset(id, offset) if *id == key.id => {
                Target::Inside(*offset)
            }
            ModuleRelocTarget::FunctionOffset(..) => return None,
        })
    }

    fn resolve(
        &self,
        key: &CodeKey,
        target: Target,
        shared: Shared<'_>,
    ) -> Option<ModuleRelocTarget> {
        let function = |index: u32| ModuleRelocTarget::User {
            namespace: FUNCTIONS,
            index,
        };
        let data = |index: u32| ModuleRelocTarget::User {
            namespace: DATA,
            index,
        };
        Some(match target {
            Target::Callable(place) => {
                let id = self.function_at(key, place)?;
                function((*self.declarations.function_ids.get(id.0)?)?.as_u32())
            }
            Target::CEntry(place) => {
                let entry = self.function_at(key, place)?;
                let mut entries = self.c_entries.iter();
                function(
                    entries
                        .find(|(_, function)| **function == entry)?
                        .0
                        .as_u32(),
                )
            }
            Target::Origin(place) => {
                let origin = key.mentions.origin_at(place)?;
                let id = (self.declarations.static_ids).get(self.first_origin + origin.0)?;
                data(id.as_u32())
            }
            Target::Function(name) => match shared.declarations.get_name(&name)? {
                FuncOrDataId::Func(id) => function(id.as_u32()),
                FuncOrDataId::Data(_) => return None,
            },
            Target::Data(name) => match shared.declarations.get_name(&name)? {
                FuncOrDataId::Data(id) => data(id.as_u32()),
                FuncOrDataId::Func(_) => return None,
            },
            Target::AddedFunction(added) => function(shared.functions as u32 + added),
            Target::AddedData(added) => data(shared.data as u32 + added),
            Target::LibCall(call) => ModuleRelocTarget::LibCall(call),
            Target::KnownSymbol(symbol) => ModuleRelocTarget::KnownSymbol(symbol),
            Target::Inside(offset) => ModuleRelocTarget::FunctionOffset(key.id, offset),
        })
    }
}

impl SavedBodies<NativeBody<'_>> for SavedCode<'_> {
    type Key = CodeKey;

    fn key(&self, body: &NativeBody<'_>) -> Option<CodeKey> {
        let declarations = self.declarations;
        let id = match body {
            NativeBody::Function(function) => declarations.function_ids[function.id.0]?,
            NativeBody::ClassDrop(class) => declarations.class_drop_function_ids[class.0],
            NativeBody::CollectionDrop(collection) => {
                declarations.collection_drop_function_ids[collection.0]
            }
            NativeBody::ClosureDrop(closure) => {
                declarations.closure_drop_function_ids[closure.id.0]
            }
            NativeBody::IoError(id) => *id,
            _ => return None,
        };
        let (key, mentions) = key(&self.program, self.facts, body)?;
        Some(CodeKey {
            id,
            key: Key::of([self.context, key]),
            home: self.program.home(&mentions),
            mentions,
        })
    }

    fn find(&self, key: &CodeKey, shared: Shared<'_>) -> Option<CompiledFunction> {
        let entry = (self.results).find::<Entry<Vec<AddedFunction>>>(key.home, key.key)?;
        let relocations = (entry.relocations.into_iter())
            .map(|(offset, kind, addend, target)| {
                Some(ModuleReloc {
                    offset,
                    kind,
                    addend,
                    name: self.resolve(key, target, shared)?,
                })
            })
            .collect::<Option<_>>()?;
        let data = (entry.data.into_iter())
            .map(|(name, linkage, contents)| {
                let (name, contents) = match contents {
                    SavedContents::Imported { writable } => (name, Contents::Imported { writable }),
                    SavedContents::Bytes { bytes, alignment } => {
                        (name, Contents::Bytes { bytes, alignment })
                    }
                    SavedContents::Callable(place) => {
                        let function = self.function_at(key, place)?;
                        (
                            Some(super::callable_symbol(function)),
                            Contents::Callable(function),
                        )
                    }
                };
                Some(AddedData {
                    name,
                    linkage,
                    contents,
                })
            })
            .collect::<Option<_>>()?;
        Some(CompiledFunction {
            id: key.id,
            alignment: entry.alignment,
            bytes: entry.bytes,
            relocations,
            added: Added::new(entry.functions, data),
        })
    }

    fn save(&self, key: &CodeKey, function: &CompiledFunction, shared: Shared<'_>) {
        let relocations = (function.relocations.iter())
            .map(|relocation| {
                let target = self.name(key, &relocation.name, shared)?;
                Some((
                    relocation.offset,
                    relocation.kind,
                    relocation.addend,
                    target,
                ))
            })
            .collect::<Option<_>>();
        let data = (function.added.data.iter())
            .map(|added| {
                let (name, contents) = match &added.contents {
                    Contents::Imported { writable } => {
                        let writable = *writable;
                        (added.name.clone(), SavedContents::Imported { writable })
                    }
                    Contents::Bytes { bytes, alignment } => {
                        let (bytes, alignment) = (bytes.clone(), *alignment);
                        (
                            added.name.clone(),
                            SavedContents::Bytes { bytes, alignment },
                        )
                    }
                    Contents::Callable(function) => {
                        (None, SavedContents::Callable(self.place(key, *function)?))
                    }
                };
                Some((name, added.linkage, contents))
            })
            .collect::<Option<_>>();
        let (Some(relocations), Some(data)) = (relocations, data) else {
            return;
        };
        let entry = Entry {
            alignment: function.alignment,
            bytes: function.bytes.clone(),
            relocations,
            functions: &function.added.functions,
            data,
        };
        self.results.save(key.home, key.key, &entry);
    }
}
