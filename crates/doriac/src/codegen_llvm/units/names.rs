//! What the units call the things they share.
//!
//! A declaration's number changes when an edit adds another one before it. A
//! name here follows from what the source declares, so that a unit an edit
//! leaves alone still starts from the same module.

use inkwell::module::{Linkage, Module};
use inkwell::values::AsValueRef;

use super::super::declarations::{Data, Declarations, Item};
use crate::class_layout::ClassId;
use crate::collections::{HashMap, HashSet};
use crate::mir;

pub(super) struct Names {
    functions: Vec<String>,
    classes: Vec<String>,
    collections: Vec<String>,
    closures: Vec<String>,
    vtables: Vec<String>,
    statics: Vec<String>,
    origins: Vec<String>,
}

impl Names {
    pub(super) fn new(program: &mir::Program) -> Self {
        let functions = distinct(program.functions.iter().map(|function| {
            let arguments = function.type_arguments.iter();
            let arguments = arguments.map(|argument| type_name(program, *argument));
            std::iter::once(function.name.clone())
                .chain(arguments)
                .collect::<Vec<_>>()
                .join("_")
        }));
        let classes = distinct(program.classes.iter().map(|class| class.name.clone()));
        let collections = (program.collection_types.iter())
            .map(|definition| type_name(program, mir::Type::Collection(definition.id)));
        let closures = (program.closure_descriptors.iter())
            .map(|closure| functions[closure.entry_function.0].clone());
        let vtables = program.interface_vtables.iter().map(|table| {
            let implementing = match table.implementing_type {
                mir::ImplementingType::Class(class) => classes[class.0].clone(),
                mir::ImplementingType::Collection(collection) => {
                    type_name(program, mir::Type::Collection(collection))
                }
                mir::ImplementingType::CollectionIterator(collection) => {
                    let collection = type_name(program, mir::Type::Collection(collection));
                    format!("{collection}_iterator")
                }
            };
            let interface = type_name(program, mir::Type::Interface(table.interface));
            format!("{implementing}_as_{interface}")
        });
        let statics = (program.statics.iter())
            .map(|property| format!("{}_{}", classes[property.class.0], property.name));
        let origins = (program.error_origins.iter()).map(|origin| origin.callable.clone());
        Self {
            collections: distinct(collections),
            closures: distinct(closures),
            vtables: distinct(vtables),
            statics: distinct(statics),
            origins: distinct(origins),
            functions,
            classes,
        }
    }

    /// Gives what `declarations` named so far the names that units use, and
    /// takes the names of what nothing outside of `module` can refer to.
    pub(super) fn apply(&self, declarations: &Declarations<'_, '_>, module: &Module<'_>) {
        let program = declarations.program();
        for (item, function) in declarations.items() {
            if let Some(name) = self.item(program, item) {
                function.as_global_value().set_name(&name);
            }
        }
        for (function, body) in declarations.nested() {
            let name = format!("doria.nested.{}", self.functions[function.0]);
            body.as_global_value().set_name(&name);
        }
        let mut shared = HashSet::default();
        for (data, global) in declarations.data() {
            shared.insert(global.as_value_ref() as usize);
            if let Some(name) = self.data(data) {
                global.set_name(&name);
            }
        }
        for global in module.get_globals() {
            if matches!(global.get_linkage(), Linkage::Private | Linkage::Internal)
                && !shared.contains(&(global.as_value_ref() as usize))
            {
                global.set_name("");
            }
        }
    }

    /// The name of `item`, unless the one it has contains no number.
    pub(super) fn item(&self, program: &mir::Program, item: Item) -> Option<String> {
        Some(match item {
            Item::Function(id) => format!("doria.fn.{}", self.functions[id.0]),
            Item::ClassDrop(id) => format!("doria.drop.{}", self.classes[id.0]),
            Item::ClassContentsDrop(id) => format!("doria.contents.{}", self.classes[id.0]),
            Item::CollectionDrop(id) => format!("doria.elements.{}", self.collections[id.0]),
            Item::ClosureDrop(id) => format!("doria.captures.{}", self.closures[id.0]),
            Item::CEntry(id) => format!("doria.c_entry.{}", self.functions[id.0]),
            Item::StreamCallback(receiver, operation) => {
                let receiver = match receiver {
                    mir::Type::Class(id) => self.classes[id.0].clone(),
                    receiver => symbol(type_name(program, receiver)),
                };
                format!("doria.stream.{operation:?}.{receiver}")
            }
            Item::Append(_)
            | Item::SharedOperation(_)
            | Item::SharedInitialize(_)
            | Item::IoError
            | Item::ProcessMain => return None,
        })
    }

    pub(super) fn data(&self, data: Data) -> Option<String> {
        Some(match data {
            Data::ClosureDescriptor(id) => format!("doria.closure.{}", self.closures[id.0]),
            Data::ClassDescriptor(id) => format!("doria.class.{}", self.classes[id.0]),
            Data::InterfaceVtable(id) => format!("doria.vtable.{}", self.vtables[id.0]),
            Data::Static(id) => format!("doria.static.{}", self.statics[id.0]),
            Data::ErrorOrigin(id) => format!("doria.origin.{}", self.origins[id.0]),
            Data::Callable(id) => format!("doria.callable.{}", self.functions[id.0]),
            Data::SourcePath(_) | Data::SourceText(_) => return None,
        })
    }
}

fn symbol(name: String) -> String {
    name.replace(|c: char| !c.is_ascii_alphanumeric(), "_")
}

/// Makes a symbol of each name. Those that are equal are counted, with a sign
/// that no other symbol contains.
fn distinct(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut known = HashMap::<String, usize>::default();
    let numbered = |name: String| {
        let name = symbol(name);
        let count = known.entry(name.clone()).or_default();
        *count += 1;
        match *count {
            1 => name,
            count => format!("{name}.{count}"),
        }
    };
    names.map(numbered).collect()
}

/// Says enough about `ty` to tell most types apart.
fn type_name(program: &mir::Program, ty: mir::Type) -> String {
    let class = |id: ClassId| program.classes[id.0].name.clone();
    match ty {
        mir::Type::Class(id) | mir::Type::NullableClass(id) => class(id),
        mir::Type::Interface(id) | mir::Type::NullableInterface(id) => {
            program.interface_types[id.0].name.clone()
        }
        mir::Type::Scalar(mir::ScalarType::Inline(ty))
        | mir::Type::NullableScalar(mir::ScalarType::Inline(ty)) => {
            ty.nominal_class().map_or_else(|| "inline".into(), class)
        }
        mir::Type::Scalar(scalar) | mir::Type::NullableScalar(scalar) => format!("{scalar:?}"),
        mir::Type::Collection(id) | mir::Type::NullableCollection(id) => {
            let definition = &program.collection_types[id.0];
            let elements = definition.key.into_iter().chain([definition.value]);
            std::iter::once(format!("{:?}", definition.kind))
                .chain(elements.map(|element| type_name(program, element)))
                .collect::<Vec<_>>()
                .join("_")
        }
        other => {
            let name = format!("{other:?}");
            name.split('(').next().unwrap_or_default().to_string()
        }
    }
}
