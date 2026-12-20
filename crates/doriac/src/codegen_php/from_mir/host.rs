//! Host operations of unsafe regions written as PHP (Decision 0148
//! sections 22 and 23, entry ABI version 1).
//!
//! The native companion library runs each unsafe region as one call and
//! calls back into the host for each statement or terminator only the host
//! runs: a Doria call, a construction, I/O, a static property, or any
//! operation on a value that stays in PHP. MIR's companion plan numbers
//! those operations. Each becomes a PHP closure over the region frame, the
//! array of the region function's locals by local number that the host
//! keeps for the region call: the closure binds each local the operation
//! touches to its frame entry and runs the operation as the function's own
//! code does. A terminator returns the index of the target it took.

use super::body::{Walk, FRAME};
use super::{malformed, Context, Emit};
use crate::mir::local_access::{statement_locals, terminator_locals};
use crate::mir::{self, HostOperationSite, LocalId, Terminator};

/// The global array of the program's host operations by operation number.
pub(super) const OPERATIONS: &str = "$__doria_companion_operations";

/// Writes every host operation of the program's companion plan.
pub(super) fn emit(context: &Context<'_>, output: &mut String) -> Emit<()> {
    let program = context.program;
    if program.companion.host_operations.is_empty() {
        return Ok(());
    }
    output.push_str(&format!("{OPERATIONS} = [];\n"));
    for operation in &program.companion.host_operations {
        output.push_str(&emit_operation(context, operation)?);
    }
    output.push('\n');
    Ok(())
}

fn emit_operation(context: &Context<'_>, operation: &mir::HostOperation) -> Emit<String> {
    let program = context.program;
    let Some(region) = program.companion.regions.get(operation.region) else {
        return malformed("a host operation names a missing region");
    };
    // The site is in the region's first lowering; every other lowering
    // numbers its locals and blocks as that one does.
    let function = context.function(region.lowerings[0].function)?;
    let Some(block) = function.blocks.get(operation.block.0) else {
        return malformed("a host operation names a missing block");
    };
    let modes = |_: mir::FunctionId, _: usize| None;
    let mut touched: Vec<LocalId> = Vec::new();
    let mut note = |local: LocalId, _| {
        if !touched.contains(&local) {
            touched.push(local);
        }
    };
    let mut walk = Walk::host(context, function, operation.successors.clone())?;
    walk.indent = 1;
    let returns = match operation.site {
        HostOperationSite::Statement(position) => {
            let Some(statement) = block.statements.get(position) else {
                return malformed("a host operation names a missing statement");
            };
            statement_locals(statement, &modes, &mut note);
            walk.statement(statement)?;
            false
        }
        HostOperationSite::Terminator => {
            terminator_locals(&block.terminator, &modes, &mut note);
            terminator(&mut walk, &block.terminator, block.id)?;
            !operation.successors.is_empty()
        }
    };
    let mut prologue = String::new();
    let mut relinks = Vec::new();
    for local in &touched {
        let name = walk.local(*local)?;
        prologue.push_str(&format!("    {name} = &${FRAME}[{}];\n", local.0));
        // A borrow local rebinds itself to the place it borrows, so the
        // frame takes the new binding back.
        if walk.reference_locals.contains(local) {
            relinks.push(format!("${FRAME}[{}] = &{name};", local.0));
        }
    }
    let body = if relinks.is_empty() {
        walk.output
    } else {
        let mut body = String::from("    try {\n");
        for line in walk.output.lines() {
            body.push_str("    ");
            body.push_str(line);
            body.push('\n');
        }
        body.push_str("    } finally {\n");
        for line in relinks {
            body.push_str(&format!("        {line}\n"));
        }
        body.push_str("    }\n");
        body
    };
    let closure = format!(
        "static function (array &${FRAME}): {} {{\n{prologue}{body}}}",
        if returns { "int" } else { "void" }
    );
    // An operation of a method or of a closure a class creates runs in that
    // class's scope, as the code around it does.
    let scope = match (&function.method, &function.closure) {
        (Some(method), _) => Some(method.class),
        (None, Some(closure)) => context.closure_class(closure.descriptor),
        (None, None) => None,
    };
    let closure = match scope {
        Some(class) => format!(
            "\\Closure::bind({closure}, null, {}::class)",
            context.names.class_symbol(class)?
        ),
        None => closure,
    };
    Ok(format!(
        "// {}: host operation {} of unsafe code\n{OPERATIONS}[{}] = {closure};\n",
        context.callable_name(function)?,
        operation.id,
        operation.id
    ))
}

/// A terminator that runs on the host: it returns the index of the target
/// it takes.
fn terminator(walk: &mut Walk<'_, '_>, terminator: &Terminator, block: mir::BlockId) -> Emit<()> {
    match terminator {
        Terminator::Branch {
            condition,
            then_block,
            else_block,
        } => {
            let condition = walk.bool(condition)?;
            let (Some(then_index), Some(else_index)) = (
                walk.host_target(*then_block)?,
                walk.host_target(*else_block)?,
            ) else {
                return malformed("a host branch is written outside a host operation");
            };
            walk.line(&format!(
                "return {condition} ? {then_index} : {else_index};"
            ));
        }
        Terminator::ErrorSwitch {
            error,
            cases,
            fallback,
        } => {
            let error = walk.local(*error)?;
            for (descriptor, target) in cases {
                let Some(descriptor) = walk.context.program.error_descriptors.get(descriptor.0)
                else {
                    return malformed("an error switch names a missing descriptor");
                };
                let class = walk.context.names.class_symbol(descriptor.class)?;
                let Some(index) = walk.host_target(*target)? else {
                    return malformed("a host error switch is written outside a host operation");
                };
                walk.line(&format!(
                    "if ({error} instanceof {class}) {{ return {index}; }}"
                ));
            }
            let Some(index) = walk.host_target(*fallback)? else {
                return malformed("a host error switch is written outside a host operation");
            };
            walk.line(&format!("return {index};"));
        }
        _ => {
            if walk.terminate(block)?.is_some() {
                return malformed("a host operation's terminator continues in PHP");
            }
        }
    }
    Ok(())
}

impl Walk<'_, '_> {
    /// A pointer operation the host runs itself: address arithmetic, the
    /// address of a place on the host inside a host operation of unsafe
    /// code, the address of a C-callable function, and handles. A pointer
    /// is a PHP `int` holding the address (Decision 0148, amendment of
    /// 2026-12-18). Every operation that reads or writes memory runs in the
    /// companion.
    pub(super) fn host_pointer(
        &mut self,
        target: Option<LocalId>,
        operation: &mir::PointerOperation,
        span: crate::source::Span,
    ) -> Emit<()> {
        let value = match operation {
            mir::PointerOperation::Address { pointer } => self.local(*pointer)?,
            mir::PointerOperation::FromAddress { address } => {
                let address = self.integer(address)?;
                let held = self.temporary("address");
                self.line(&format!("${held} = {address};"));
                format!("(${held} === 0 ? null : ${held})")
            }
            mir::PointerOperation::Offset {
                pointer,
                count,
                scale,
            } => {
                let pointer = self.local(*pointer)?;
                let count = self.integer(count)?;
                format!(
                    "__DoriaCompanion::offset({pointer}, {count}, {scale}, {}, {}, {})",
                    self.location(span, span.start),
                    self.location(span, span.end),
                    self.callable
                )
            }
            mir::PointerOperation::AddressOf { place, offset } => {
                let address = self.pinned_place(place)?;
                if *offset == 0 {
                    address
                } else {
                    format!("{address} + {offset}")
                }
            }
            // The address of the function's callback entry in the native
            // companion library, which forwards to it.
            mir::PointerOperation::CEntryAddress { function } => {
                let Some(callback) = self
                    .context
                    .program
                    .companion
                    .callbacks
                    .iter()
                    .find(|callback| callback.function == *function)
                else {
                    return malformed("a C-callable function has no callback entry");
                };
                format!(
                    "__DoriaCompanion::callbackAddress({})",
                    super::emit_php_string_literal(&callback.entry_symbol())
                )
            }
            mir::PointerOperation::CreateHandle { value } => {
                self.context.uses_handles.set(true);
                let value = self.rvalue(value)?;
                format!("__DoriaHandles::create({value})")
            }
            mir::PointerOperation::FromHandle {
                handle, reclaim, ..
            } => {
                self.context.uses_handles.set(true);
                let handle = self.local(*handle)?;
                format!("__DoriaHandles::value({handle}, {reclaim})")
            }
            mir::PointerOperation::Read { .. }
            | mir::PointerOperation::Write { .. }
            | mir::PointerOperation::RegionData { .. }
            | mir::PointerOperation::ForeignStringData { .. }
            | mir::PointerOperation::ReadForeignString { .. }
            | mir::PointerOperation::ForeignRange { .. } => {
                return malformed("a pointer operation that reaches memory runs on the host")
            }
        };
        match target {
            Some(target) => {
                let target = self.local(target)?;
                self.line(&format!("{target} = {value};"));
            }
            None => self.line(&format!("{value};")),
        }
        Ok(())
    }

    /// The address of `place`, a place on the host a pointer of unsafe
    /// code addresses. The host pins a native copy of the place for the
    /// rest of the region call, and every control transfer keeps it in
    /// step with the place, as for a lent region. An element of a list
    /// pins the whole list, so neighboring elements keep their native
    /// distance; a region over foreign memory is addressed in place. A
    /// present `?T` is addressed at its payload, as native output lays it
    /// out.
    fn pinned_place(&mut self, place: &mir::InlinePlace) -> Emit<String> {
        use mir::InlinePlace;
        let nullable_payload = |ty: mir::Type, present: bool| -> Emit<u32> {
            if !present {
                return Ok(0);
            }
            crate::native_closure_abi::nullable_payload_offset(ty, 8).map_or_else(
                || malformed("a narrowed place holds no nullable inline value"),
                Ok,
            )
        };
        let (key, ty, place, present) = match *place {
            InlinePlace::Local(local) | InlinePlace::NullableLocalAssumeNonNull(local) => {
                self.materialize(local)?;
                let Some(definition) = self.function.locals.get(local.0) else {
                    return malformed("a pinned place names a missing local");
                };
                (
                    format!("\"l{}\"", local.0),
                    definition.ty,
                    self.local(local)?,
                    matches!(place, InlinePlace::NullableLocalAssumeNonNull(_)),
                )
            }
            InlinePlace::Property { object, property }
            | InlinePlace::NullablePropertyAssumeNonNull { object, property } => {
                self.materialize(object)?;
                let Some(definition) = self
                    .context
                    .class(property.class)?
                    .properties
                    .get(property.index)
                    .filter(|definition| definition.id == property)
                else {
                    return malformed("a pinned place names a missing property");
                };
                let target = self.local(object)?;
                (
                    format!("spl_object_id({target}) . \":{}\"", property.index),
                    definition.ty,
                    self.property(object, property)?,
                    matches!(place, InlinePlace::NullablePropertyAssumeNonNull { .. }),
                )
            }
            InlinePlace::Static(id) | InlinePlace::NullableStaticAssumeNonNull(id) => {
                let Some(definition) = self.context.program.statics.get(id.0) else {
                    return malformed("a pinned place names a missing static");
                };
                (
                    format!("\"s{}\"", id.0),
                    definition.ty,
                    self.context.static_property(id)?,
                    matches!(place, InlinePlace::NullableStaticAssumeNonNull(_)),
                )
            }
            InlinePlace::CollectionElement {
                collection,
                index,
                index_span,
                ..
            }
            | InlinePlace::NullableCollectionElementAssumeNonNull {
                collection,
                index,
                index_span,
                ..
            } => {
                let present = matches!(
                    place,
                    InlinePlace::NullableCollectionElementAssumeNonNull { .. }
                );
                self.materialize(collection)?;
                let (storage, definition) = self.storage_of(collection)?;
                let element = definition.value;
                let site = self.site_arguments(index_span);
                let values = self.local(collection)?;
                let position = self.local(index)?;
                // Checking addresses elements of `T[]` and `List<T>` only,
                // which PHP holds as lists.
                if storage != super::collections::Storage::List {
                    return malformed("a pinned element lies in a collection that is not a list");
                }
                let codec = native_codec(
                    self.context,
                    mir::UnsafeRegionValue::of(
                        index,
                        element,
                        &self.context.program.collection_types,
                    ),
                    element,
                )?;
                self.context.uses_array_regions.set(true);
                let payload = nullable_payload(element, present)?;
                return Ok(format!(
                    "__DoriaCompanion::pinElement(\"c{}\", {codec}, {values}, {position}, {site}) + {payload}",
                    collection.0
                ));
            }
            InlinePlace::RegionElement {
                region,
                index,
                index_span,
            } => {
                let Some(definition) = self.function.locals.get(region.0) else {
                    return malformed("a pinned place names a missing region local");
                };
                let ty = definition.ty;
                let writable = matches!(
                    ty,
                    mir::Type::Region(kind) | mir::Type::NullableRegion(kind) if kind.is_writable()
                );
                // Checking addresses elements of typed array regions only.
                let (_, true) = element_type(self.context, ty)? else {
                    return malformed("a pinned region element lies in a byte region");
                };
                self.context.uses_array_regions.set(true);
                let codec = element_codec(self.context, ty)?;
                let site = self.site_arguments(index_span);
                let region = self.local(region)?;
                let index = self.local(index)?;
                return Ok(format!(
                    "__DoriaCompanion::regionElement({region}, {index}, [true, {codec}, {writable}], {site})"
                ));
            }
        };
        let codec = native_codec(
            self.context,
            mir::UnsafeRegionValue::of(LocalId(0), ty, &self.context.program.collection_types),
            ty,
        )?;
        let payload = nullable_payload(ty, present)?;
        Ok(format!(
            "__DoriaCompanion::pin({key}, {codec}, {place}) + {payload}"
        ))
    }
}

/// How PHP holds a native value: its pack format and size, and its form:
/// 0 a number, 1 a `bool`, 2 a case of a PHP enum (its case index), 3 an
/// inline value object (its storage words), 4 a foreign struct or union
/// (a PHP string of its bytes in the target's C layout).
fn native_form(ty: mir::Type) -> Option<(&'static str, u64, u8)> {
    use crate::numeric::{FloatType, IntegerType};
    let scalar = match ty {
        mir::Type::Scalar(scalar) | mir::Type::NullableScalar(scalar) => scalar,
        mir::Type::ForeignAggregate(aggregate) | mir::Type::NullableForeignAggregate(aggregate) => {
            return Some(("a", u64::from(aggregate.size), 4))
        }
        _ => return None,
    };
    Some(match scalar {
        mir::ScalarType::Integer(integer) => {
            let format = match integer {
                IntegerType::Int8 => "c",
                IntegerType::UInt8 => "C",
                IntegerType::Int16 => "s",
                IntegerType::UInt16 => "S",
                IntegerType::Int32 => "l",
                IntegerType::UInt32 => "L",
                IntegerType::Int64 => "q",
                IntegerType::UInt64 => "Q",
            };
            (format, u64::from(integer.storage_bytes()), 0)
        }
        mir::ScalarType::Float(FloatType::Float32) => ("f", 4, 0),
        mir::ScalarType::Float(FloatType::Float64) => ("d", 8, 0),
        mir::ScalarType::Bool => ("C", 1, 1),
        mir::ScalarType::Enum(_) => ("l", 4, 2),
        // A pointer and a C function pointer are a PHP `int` holding the
        // address (Decision 0148, amendment of 2026-12-18).
        mir::ScalarType::Inline(crate::inline_value::InlineValueType::Pointer) => ("q", 8, 0),
        mir::ScalarType::Inline(inline) if !inline.requires_owned_cleanup() => {
            ("q", u64::from(inline.storage_bytes()), 3)
        }
        mir::ScalarType::Inline(_) => return None,
    })
}

/// The PHP codec of a native value of type `ty` crossing as `value`:
/// `[format, size, slotSize, nullForm, payloadOffset, form, class]`.
/// `nullForm` is 0 for a value with no presence, 1 for a presence word
/// then the value at `payloadOffset`, 2 for a value whose all-zero form is
/// null, and 3 for a presence byte then the value at `payloadOffset` (the
/// nullable layout of a foreign struct or union); `class` names the enum or
/// inline value class.
pub(super) fn native_codec(
    context: &Context<'_>,
    value: mir::UnsafeRegionValue,
    ty: mir::Type,
) -> Emit<String> {
    let Some((format, size, form)) = native_form(ty) else {
        return malformed("a native slot holds a value with no C layout");
    };
    let Some((slot_size, _)) = crate::native_abi::companion_slot_layout(value, ty) else {
        return malformed("a native slot has no layout");
    };
    let (null_form, payload) = match ty {
        mir::Type::NullableScalar(scalar) if value.nullable => {
            match crate::native_closure_abi::nullable_scalar_form(scalar, 8) {
                crate::native_closure_abi::NullableScalarForm::Tagged { payload_offset } => {
                    (1, payload_offset)
                }
                crate::native_closure_abi::NullableScalarForm::ZeroIsNull => (2, 0),
            }
        }
        mir::Type::NullableForeignAggregate(aggregate) if value.nullable => {
            (3, aggregate.nullable_payload_offset)
        }
        _ => (0, 0),
    };
    let class = match ty {
        // An enum crosses as its case index: the codec lists the cases by
        // index.
        mir::Type::Scalar(mir::ScalarType::Enum(id))
        | mir::Type::NullableScalar(mir::ScalarType::Enum(id)) => {
            let Some(definition) = context.program.enums.get(id.0) else {
                return malformed("a native slot names a missing enum");
            };
            let mut cases = definition.cases.iter().collect::<Vec<_>>();
            cases.sort_by_key(|case| case.id.index);
            if cases
                .iter()
                .enumerate()
                .any(|(position, case)| case.id.index != position)
            {
                return malformed("an enum's case indexes are not its positions");
            }
            let cases = cases
                .into_iter()
                .map(|case| {
                    context.names.enum_case(crate::enums::EnumValue {
                        enum_id: id,
                        case_id: case.id,
                    })
                })
                .collect::<Emit<Vec<_>>>()?;
            format!("[{}]", cases.join(", "))
        }
        mir::Type::Scalar(mir::ScalarType::Inline(inline))
        | mir::Type::NullableScalar(mir::ScalarType::Inline(inline))
            if form == 3 =>
        {
            super::emit_php_string_literal(&context.names.inline_symbol(inline)?)
        }
        _ => "null".to_string(),
    };
    Ok(format!(
        "[{}, {size}, {slot_size}, {null_form}, {payload}, {form}, {class}]",
        super::emit_php_string_literal(format)
    ))
}

/// The element type of a `Bytes`, `T[]` or region type.
fn element_type(context: &Context<'_>, ty: mir::Type) -> Emit<(mir::Type, bool)> {
    let byte = mir::Type::Scalar(mir::ScalarType::Integer(crate::numeric::IntegerType::UInt8));
    let collection = match ty {
        mir::Type::Region(kind) | mir::Type::NullableRegion(kind) => match kind.array {
            Some(array) => array,
            None => return Ok((byte, false)),
        },
        mir::Type::Collection(id) => id,
        _ => return malformed("a buffer or region slot holds another value"),
    };
    match context.program.collection_types.get(collection.0) {
        Some(definition) if definition.kind == mir::CollectionKind::Bytes => Ok((byte, false)),
        Some(definition) => Ok((definition.value, true)),
        None => malformed("a slot names a missing collection type"),
    }
}

/// The codec of a value of type `ty` stored in C layout: a field of a
/// foreign struct or union, or an element (`native_codec`).
pub(super) fn c_codec(context: &Context<'_>, ty: mir::Type) -> Emit<String> {
    native_codec(
        context,
        mir::UnsafeRegionValue::of(LocalId(0), ty, &context.program.collection_types),
        ty,
    )
}

/// The codec of an element of `ty`, a `T[]` or region type
/// (`native_codec`).
pub(super) fn element_codec(context: &Context<'_>, ty: mir::Type) -> Emit<String> {
    let (element, _) = element_type(context, ty)?;
    native_codec(
        context,
        mir::UnsafeRegionValue::of(LocalId(0), element, &context.program.collection_types),
        element,
    )
}

/// One slot as PHP, `[local, offset, kind, codec]`: a native value's codec
/// (`native_codec`); for a buffer `[array, element]`, whether it is a `T[]`
/// and its element's codec; for a region `[array, element, writable]`; for
/// a foreign string the size of its code unit.
fn slot(
    context: &Context<'_>,
    function: &mir::Function,
    slot: &mir::CompanionSlot,
) -> Emit<String> {
    let Some(local) = function.locals.get(slot.value.local.0) else {
        return malformed("a slot names a missing local");
    };
    let element = |context: &Context<'_>, ty: mir::Type| -> Emit<(bool, String)> {
        let (element, array) = element_type(context, ty)?;
        let codec = native_codec(
            context,
            mir::UnsafeRegionValue::of(
                slot.value.local,
                element,
                &context.program.collection_types,
            ),
            element,
        )?;
        Ok((array, codec))
    };
    let (kind, codec) = match slot.value.kind {
        mir::UnsafeRegionValueKind::Native => ("n", native_codec(context, slot.value, local.ty)?),
        mir::UnsafeRegionValueKind::Text => ("t", "null".to_string()),
        mir::UnsafeRegionValueKind::Buffer => {
            let (array, codec) = element(context, local.ty)?;
            ("b", format!("[{array}, {codec}]"))
        }
        mir::UnsafeRegionValueKind::Region => {
            let (array, codec) = element(context, local.ty)?;
            if array {
                context.uses_array_regions.set(true);
            }
            let writable = matches!(
                local.ty,
                mir::Type::Region(kind) | mir::Type::NullableRegion(kind) if kind.is_writable()
            );
            ("r", format!("[{array}, {codec}, {writable}]"))
        }
        // A foreign string crosses as its code units and their count; the
        // codec is the size of one code unit.
        mir::UnsafeRegionValueKind::ForeignString => {
            let mir::Type::Collection(collection) = local.ty else {
                return malformed("a foreign string slot holds another value");
            };
            let Some(mir::CollectionKind::ForeignString(encoding)) = context
                .program
                .collection_types
                .get(collection.0)
                .map(|definition| definition.kind)
            else {
                return malformed("a foreign string slot holds another collection");
            };
            context.uses_foreign_strings.set(true);
            ("s", encoding.unit_bytes().to_string())
        }
        mir::UnsafeRegionValueKind::HostToken => {
            return malformed("a slot record holds a host token, which stays in the frame")
        }
    };
    Ok(format!(
        "[{}, {}, {}, {codec}]",
        slot.value.local.0,
        slot.offset,
        super::emit_php_string_literal(kind)
    ))
}

/// One slot record as PHP: `[slot, ...]`.
fn record(
    context: &Context<'_>,
    function: &mir::Function,
    record: &mir::SlotRecord,
) -> Emit<String> {
    let slots = record
        .slots
        .iter()
        .map(|candidate| slot(context, function, candidate))
        .collect::<Emit<Vec<_>>>()?;
    Ok(format!("[{}]", slots.join(", ")))
}

/// The companion's tables the PHP host reads: each region entry with its
/// records, each host operation's records, each binding entry and each
/// callback.
pub(super) fn tables(context: &Context<'_>, callbacks: &[String]) -> Emit<String> {
    let program = context.program;
    let companion = &program.companion;
    if companion.regions.is_empty() && companion.callbacks.is_empty() {
        return Ok(String::new());
    }
    let index = |offset: Option<u64>| offset.map_or_else(|| "null".to_string(), |o| o.to_string());
    let mut output = String::from("$__doria_companion_regions = [\n");
    for region in &companion.regions {
        let function = context.function(region.lowerings[0].function)?;
        output.push_str(&format!(
            "    [{}, {}, {}, {}, {}, {}],\n",
            super::emit_php_string_literal(&region.entry_symbol()),
            region.inputs.size,
            region.outputs.size,
            index(region.outputs.index),
            record(context, function, &region.inputs)?,
            record(context, function, &region.outputs)?,
        ));
    }
    output.push_str("];\n$__doria_companion_host_operations = [\n");
    for operation in &companion.host_operations {
        let Some(region) = companion.regions.get(operation.region) else {
            return malformed("a host operation names a missing region");
        };
        let function = context.function(region.lowerings[0].function)?;
        output.push_str(&format!(
            "    {} => [{}, {}, {}],\n",
            operation.id,
            record(context, function, &operation.arguments)?,
            record(context, function, &operation.results)?,
            index(operation.results.index),
        ));
    }
    output.push_str("];\n$__doria_companion_bindings = [\n");
    for binding in &companion.bindings {
        output.push_str(&format!(
            "    {} => [{}, {}, {}, {}, {}],\n",
            binding.index,
            super::emit_php_string_literal(&binding.entry_symbol()),
            record(context, &binding.entry, &binding.arguments)?,
            record(context, &binding.entry, &binding.results)?,
            binding.arguments.size,
            binding.results.size,
        ));
    }
    output.push_str("];\n$__doria_companion_callbacks = [\n");
    for (callback, function) in companion.callbacks.iter().zip(callbacks) {
        output.push_str(&format!(
            "    {} => [{}, {}, {}],\n",
            callback.operation,
            super::emit_php_string_literal(function),
            record(context, &callback.forwarder, &callback.arguments)?,
            record(context, &callback.forwarder, &callback.results)?,
        ));
    }
    output.push_str("];\n");
    Ok(output)
}
