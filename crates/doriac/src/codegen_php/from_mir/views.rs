//! Interface values whose PHP representation differs from their source.
//!
//! PHP calls a method by name, and an object is its own interface value, so
//! most of MIR's interface tables and covariant return adapters are the
//! methods PHP already declares. Two kinds of value need more:
//!
//! - A collection is a PHP array or collection object, which has no
//!   methods. Its interface value is a view object of a class written for
//!   its interface table, whose methods call the table's MIR functions; an
//!   iterator over it is a cursor object.
//! - A method whose result PHP represents differently from the result its
//!   virtual family or interface requires (a collection where an interface
//!   value is required) cannot be the method PHP dispatches to by that name.
//!   PHP declares the method under an exact name and its return adapter
//!   under the family's, and a call that dispatches reads the adapted
//!   result back. An interface method gets a view method of its own, which
//!   every implementing class declares to call its MIR interface entry.

use crate::collections::HashSet;

use super::body::Walk;
use super::names::Names;
use super::{malformed, Context, Emit};
use crate::class_layout::ClassId;
use crate::mir::{self, FunctionId, InterfaceTypeId, ReturnType, Type};

/// Whether PHP represents values of `left` and `right` the same way: an
/// object, or null, stays the object whatever class or interface types it.
pub(super) fn same_representation(left: Type, right: Type) -> bool {
    // A pointer is a PHP `int`; every other inline value is an object.
    let object = |ty: Type| match ty {
        Type::Scalar(mir::ScalarType::Inline(inline))
        | Type::NullableScalar(mir::ScalarType::Inline(inline)) => {
            inline != crate::inline_value::InlineValueType::Pointer
        }
        ty => matches!(
            ty,
            Type::Class(_)
                | Type::NullableClass(_)
                | Type::Interface(_)
                | Type::NullableInterface(_)
        ),
    };
    left == right
        || object(left) && object(right)
        || crate::native_abi::nullable_payload_type(left) == Some(right)
        || crate::native_abi::nullable_payload_type(right) == Some(left)
}

fn same_result(left: ReturnType, right: ReturnType) -> bool {
    match (left, right) {
        (ReturnType::Value(left), ReturnType::Value(right)) => same_representation(left, right),
        (ReturnType::Void, ReturnType::Void) => true,
        _ => false,
    }
}

/// Methods whose return adapter changes how PHP represents the result.
pub(super) fn adapted_methods(program: &mir::Program) -> HashSet<FunctionId> {
    program
        .functions
        .iter()
        .filter_map(|function| {
            let adapter = function.method.as_ref()?.return_adapter?;
            let implementation = program.functions.get(adapter.implementation.0)?;
            (!same_result(function.return_type, implementation.return_type))
                .then_some(adapter.implementation)
        })
        .collect()
}

/// Whether PHP declares a method of a class: a direct variant and a return
/// adapter PHP has no use for are the implementation itself.
pub(super) fn declares_method(names: &Names<'_>, function: &mir::Function) -> bool {
    let Some(method) = &function.method else {
        return false;
    };
    method.direct_entry_of.is_none()
        && function.closure.is_none()
        && method
            .return_adapter
            .is_none_or(|adapter| names.adapted(adapter.implementation))
}

/// Interface methods that need a view method: some class's method of the
/// interface method's name, the one PHP would dispatch to, takes or returns
/// a value PHP represents differently from the interface method's.
pub(super) fn viewed_methods(names: &Names<'_>) -> Emit<HashSet<(InterfaceTypeId, usize)>> {
    let program = names.program();
    let mut viewed = HashSet::default();
    for table in &program.interface_vtables {
        let mir::ImplementingType::Class(class) = table.implementing_type else {
            continue;
        };
        for (slot, entry) in table.methods.iter().enumerate() {
            let Some(entry) = program.functions.get(entry.0) else {
                return malformed("an interface table names a missing function");
            };
            let name = names.interface_member(table.interface, slot)?;
            let dispatched = dispatched_method(names, class, &name)?;
            let same = dispatched.is_some_and(|method| {
                method.params.len() == entry.params.len()
                    && method.params.iter().zip(&entry.params).skip(1).all(
                        |(method_parameter, entry_parameter)| match (
                            method.locals.get(method_parameter.0),
                            entry.locals.get(entry_parameter.0),
                        ) {
                            (Some(left), Some(right)) => same_representation(left.ty, right.ty),
                            _ => false,
                        },
                    )
                    && same_result(method.return_type, entry.return_type)
            });
            if !same {
                viewed.insert((table.interface, slot));
            }
        }
    }
    Ok(viewed)
}

/// The method PHP runs for a call by `name` on an object of `class`: the
/// nearest class in its ancestry that declares one.
fn dispatched_method<'a>(
    names: &Names<'a>,
    class: ClassId,
    name: &str,
) -> Emit<Option<&'a mir::Function>> {
    let program = names.program();
    let mut current = Some(class);
    let mut depth = 0;
    while let Some(class) = current {
        for function in &program.functions {
            if function.receiver_mode.is_some()
                && function
                    .method
                    .as_ref()
                    .is_some_and(|method| method.class == class)
                && declares_method(names, function)
                && names.method_symbol(function)? == name
            {
                return Ok(Some(function));
            }
        }
        depth += 1;
        if depth > program.classes.len() {
            return malformed("class hierarchy has a cycle");
        }
        current = program.classes.get(class.0).and_then(|class| class.parent);
    }
    Ok(None)
}

/// The class of a collection's interface values for one interface table.
pub(super) fn view_class(context: &Context<'_>, table: mir::InterfaceVtableId) -> Emit<String> {
    let Some(table) = context.program.interface_vtables.get(table.0) else {
        return malformed("MIR names a missing interface table");
    };
    let (kind, collection) = match table.implementing_type {
        mir::ImplementingType::Collection(collection) => ("View", collection),
        mir::ImplementingType::CollectionIterator(collection) => ("Cursor", collection),
        mir::ImplementingType::Class(_) => {
            return malformed("a class's interface value has no view class")
        }
    };
    let collection = context
        .names
        .resolved_identity(&Type::Collection(collection))?;
    let interface = context
        .names
        .resolved_identity(&Type::Interface(table.interface))?;
    Ok(format!(
        "__DoriaCollection{kind}_{}",
        super::super::hex_bytes(format!("{collection}:{interface}").as_bytes())
    ))
}

/// Declares the view and cursor classes of every collection interface table.
pub(super) fn emit_collection_views(context: &Context<'_>, output: &mut String) -> Emit<()> {
    for table in &context.program.interface_vtables {
        let state = match table.implementing_type {
            mir::ImplementingType::Class(_) => continue,
            mir::ImplementingType::Collection(_) => VIEW_MEMBERS,
            mir::ImplementingType::CollectionIterator(_) => CURSOR_MEMBERS,
        };
        let marker = match table.implementing_type {
            mir::ImplementingType::Collection(_) => ", __DoriaValueView",
            _ => "",
        };
        output.push_str(&format!(
            "final class {} implements {}{marker}\n{{\n{state}",
            view_class(context, table.id)?,
            context
                .names
                .interface_specialization_symbol(table.interface)?
        ));
        for (slot, entry) in table.methods.iter().enumerate() {
            let name = context.names.interface_method(table.interface, slot)?;
            output.push_str(&forwarder(context, &name, *entry)?);
        }
        output.push_str("}\n\n");
    }
    Ok(())
}

/// A collection's interface value holds the collection: borrowed, as a
/// copy PHP shares until a write, or owned, dropped when MIR drops the
/// interface value.
const VIEW_MEMBERS: &str = r#"    public function __construct(public mixed $value)
    {
    }
    public static function __doriaFrom(mixed $value): ?self
    {
        return $value === null ? null : new self($value);
    }
    public function __doriaTake(): mixed
    {
        $value = $this->value;
        $this->value = null;
        return $value;
    }
    public function __doriaDrop(): void
    {
        $value = $this->__doriaTake();
        __doria_drop_value($value);
    }
"#;

/// An iterator over a collection borrows it and keeps its position.
const CURSOR_MEMBERS: &str = r#"    public int $position = 0;
    public function __construct(public mixed $source)
    {
    }
    public function __doriaAdvance(): void
    {
        if ($this->position < count($this->source)) {
            $this->position++;
        }
    }
"#;

/// The view methods a class declares: one for each interface method that
/// needs one, calling the class's MIR interface entry.
pub(super) fn emit_class_views(
    context: &Context<'_>,
    class: ClassId,
    output: &mut String,
) -> Emit<()> {
    for table in &context.program.interface_vtables {
        if table.implementing_type != mir::ImplementingType::Class(class) {
            continue;
        }
        for (slot, entry) in table.methods.iter().enumerate() {
            if !context.names.viewed(table.interface, slot) {
                continue;
            }
            if !output.ends_with("{\n") {
                output.push('\n');
            }
            let name = context.names.interface_method(table.interface, slot)?;
            output.push_str(&forwarder(context, &name, *entry)?);
        }
    }
    Ok(())
}

/// Whether PHP declares an interface table's MIR function: every
/// collection table's, and a class table's for the methods it dispatches
/// through a view method.
pub(super) fn declares_entry(
    context_names: &Names<'_>,
    table: &mir::InterfaceVtable,
    slot: usize,
) -> bool {
    match table.implementing_type {
        mir::ImplementingType::Class(_) => context_names.viewed(table.interface, slot),
        mir::ImplementingType::Collection(_) | mir::ImplementingType::CollectionIterator(_) => true,
    }
}

/// A method named `name` that calls the MIR function `entry` with the
/// object as its first argument.
fn forwarder(context: &Context<'_>, name: &str, entry: FunctionId) -> Emit<String> {
    let entry = context.function(entry)?;
    let mut forwarded = Vec::new();
    let mut receiver = "$this";
    for (index, local) in entry.params.iter().enumerate() {
        let Some(definition) = entry.locals.get(local.0) else {
            return malformed("parameter names a missing local");
        };
        let reference = entry.parameter_modes.get(index)
            == Some(&mir::FunctionParameterMode::Writable)
            && entry.is_writable_borrowed_place(*local);
        if index == 0 {
            // PHP passes `$this` by reference only from a variable.
            if reference {
                receiver = "$receiver";
            }
            continue;
        }
        forwarded.push(super::fields::Forwarded {
            index,
            ty: definition.ty,
            reference,
            fields: context.passes_fields(entry.id, index),
        });
    }
    let in_fields = match entry.return_type {
        ReturnType::Value(ty) if context.returns_fields(entry.id) => Some(ty),
        _ => None,
    };
    let (parameters, rest) = super::fields::forwarded(context, &forwarded, in_fields)?;
    let arguments: Vec<String> = std::iter::once(receiver.to_string()).chain(rest).collect();
    let return_hint = match (entry.return_type, in_fields) {
        (_, Some(ty)) => super::fields::returned_hint(context, ty)?,
        (ReturnType::Void, _) => ": void".to_string(),
        (ReturnType::Value(ty), _) => context
            .names
            .type_hint(&ty)
            .map(|hint| format!(": {hint}"))
            .unwrap_or_default(),
    };
    let mut body = String::new();
    if receiver == "$receiver" {
        body.push_str("        $receiver = $this;\n");
    }
    let call = format!(
        "{}({})",
        context.names.function_symbol(entry)?,
        arguments.join(", ")
    );
    body.push_str(&match entry.return_type {
        ReturnType::Void => format!("        {call};\n"),
        ReturnType::Value(_) => format!("        return {call};\n"),
    });
    Ok(format!(
        "    public function {name}({}){return_hint}\n    {{\n{body}    }}\n",
        parameters.join(", ")
    ))
}

impl Walk<'_, '_> {
    /// A value's interface value: an object is its own, and a collection's
    /// is a view object holding it.
    pub(super) fn value_interface(
        &mut self,
        value: &mir::Rvalue,
        table: mir::InterfaceVtableId,
    ) -> Emit<String> {
        let Some(definition) = self.context.program.interface_vtables.get(table.0) else {
            return malformed("MIR names a missing interface table");
        };
        let text = self.rvalue(value)?;
        match definition.implementing_type {
            mir::ImplementingType::Class(_) => Ok(text),
            // An absent collection's interface value is absent.
            mir::ImplementingType::Collection(_)
                if crate::native_abi::nullable_payload_type(value.ty()).is_some() =>
            {
                Ok(format!(
                    "{}::__doriaFrom({text})",
                    view_class(self.context, table)?
                ))
            }
            mir::ImplementingType::Collection(_) => {
                Ok(format!("new {}({text})", view_class(self.context, table)?))
            }
            mir::ImplementingType::CollectionIterator(_) => {
                malformed("a value converts to a cursor's interface")
            }
        }
    }

    /// A new iterator over a collection.
    pub(super) fn new_cursor(
        &mut self,
        source: mir::LocalId,
        table: mir::InterfaceVtableId,
    ) -> Emit<String> {
        Ok(format!(
            "new {}({})",
            view_class(self.context, table)?,
            self.local(source)?
        ))
    }

    /// A dispatched call's result read back from the representation its
    /// virtual family requires: a collection from its interface value.
    pub(super) fn adapted_result(&self, callee: &mir::Function, call: String) -> Emit<String> {
        let family = callee
            .method
            .as_ref()
            .and_then(|method| method.virtual_family.as_ref())
            .map(|family| family.return_type);
        match (family, callee.return_type) {
            (
                Some(ReturnType::Value(Type::Interface(_))),
                ReturnType::Value(Type::Collection(_)),
            ) => Ok(format!("{call}->__doriaTake()")),
            (
                Some(ReturnType::Value(Type::NullableInterface(_))),
                ReturnType::Value(Type::NullableCollection(_) | Type::Collection(_)),
            ) => Ok(format!("{call}?->__doriaTake()")),
            // MIR validation rebuilds each return adapter: a result whose
            // PHP representation differs from its family's is a collection
            // the family returns as an interface value.
            _ => malformed("a return adapter changes a result PHP represents alike"),
        }
    }
}
