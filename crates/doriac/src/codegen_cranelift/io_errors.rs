//! The Error that a failed I/O operation throws.
//!
//! The runtime describes a failure in a report, and the program builds the
//! Error class from it. One function of the object does that for every
//! operation, so an operation costs its caller a call on the path that
//! failed instead of the construction of both classes.

use super::*;

/// The stack slot of a report: an operation's tag and value, then the Error's
/// message, path, system code, valid, invalid and transferred byte counts,
/// and the packed description `CHECKED_IO_META_*` names. Every field has
/// eight bytes.
#[derive(Clone, Copy)]
pub(super) struct Report(StackSlot);

const FIELDS: usize = 9;

fn offset(field: usize) -> i32 {
    (field * 8) as i32
}

impl Report {
    pub(super) fn address(
        self,
        builder: &mut FunctionBuilder,
        pointer: ClifType,
        field: usize,
    ) -> Value {
        builder.ins().stack_addr(pointer, self.0, offset(field))
    }

    pub(super) fn load(
        self,
        builder: &mut FunctionBuilder,
        pointer: ClifType,
        ty: ClifType,
        field: usize,
    ) -> Value {
        builder.ins().stack_load(pointer, ty, self.0, offset(field))
    }
}

/// Takes the caller's frame, the report and where the Error goes. Nothing is
/// declared for a program that performs no I/O.
pub(super) fn declare(
    module: &mut ObjectModule,
    program: &mir::Program,
) -> Result<Option<FuncId>, BackendError> {
    let mut blocks = (program.functions.iter()).flat_map(|function| &function.blocks);
    if !blocks.any(|block| matches!(block.terminator, mir::Terminator::CheckedIo { .. })) {
        return Ok(None);
    }
    let pointer = module.target_config().pointer_type();
    let mut signature = module.make_signature();
    signature.params.extend([AbiParam::new(pointer); 3]);
    module
        .declare_function("__doria_io_error", Linkage::Local, &signature)
        .map(Some)
        .map_err(|error| backend_failure(error.to_string()))
}

impl LoweringResources<'_, '_> {
    /// The report that every operation of the function writes. Nothing reads
    /// it after the operation's own success or failure path.
    pub(super) fn io_report(&mut self, builder: &mut FunctionBuilder) -> Report {
        *self.io_report.get_or_insert_with(|| {
            Report(builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                offset(FIELDS) as u32,
                3,
            )))
        })
    }

    /// The report with every field empty.
    pub(super) fn empty_io_report(&mut self, builder: &mut FunctionBuilder) -> Report {
        let report = self.io_report(builder);
        let pointer = self.module.target_config().pointer_type();
        let zero = builder.ins().iconst(types::I64, 0);
        for field in 0..FIELDS {
            builder
                .ins()
                .stack_store(pointer, zero, report.0, offset(field));
        }
        report
    }

    /// Where the runtime stores an Error of the program that it passes on. It
    /// checks that it does not write over another one.
    pub(super) fn emptied_error(
        &mut self,
        builder: &mut FunctionBuilder,
        error: mir::LocalId,
    ) -> Result<Value, BackendError> {
        let pointer = self.module.target_config().pointer_type();
        let slot = local_slot(self.local_slots, error)?;
        let address = builder.ins().stack_addr(pointer, slot, 0);
        zero_inline_bytes(builder, address, pointer.bytes() * 2, pointer);
        Ok(address)
    }

    /// Stores the reported Error in `error` and goes on to `failure`.
    pub(super) fn store_io_error(
        &mut self,
        builder: &mut FunctionBuilder,
        error: mir::LocalId,
        failure: Block,
    ) -> Result<(), BackendError> {
        let id = (self.io_error_function_id)
            .ok_or_else(|| malformed_mir("checked I/O in a program that performs none"))?;
        let pointer = self.module.target_config().pointer_type();
        let report = self.io_report(builder).address(builder, pointer, 0);
        let error = local_slot(self.local_slots, error)?;
        let error = builder.ins().stack_addr(pointer, error, 0);
        let function = self.module.declare_func_in_func(id, builder.func);
        builder
            .ins()
            .call(function, &[self.current_frame, report, error]);
        builder.ins().jump(failure, &[]);
        Ok(())
    }
}

pub(super) fn lower(
    module: &FunctionModule<'_>,
    program: &mir::Program,
    id: FuncId,
    declarations: &DeclaredNativeItems<'_>,
) -> Result<(FuncId, Context), BackendError> {
    let mut context = module.make_context();
    context.func.signature = module.signature_of(id);
    let mut builder_context = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let &[frame, report, error] = builder.block_params(entry) else {
        return Err(malformed_mir("an I/O Error function takes three words"));
    };
    let mut resources = LoweringResources::between_functions(module, program, declarations, frame);
    let flags = cranelift_codegen::ir::MachMemFlags::trusted();
    let meta = builder
        .ins()
        .load(types::I64, flags, report, offset(FIELDS - 1));
    let kind = checked_io_meta_byte(&mut builder, meta, CHECKED_IO_META_KIND_SHIFT);
    for (expected, name) in [
        (CHECKED_IO_ERROR_IO, crate::compiler_known_io::IO_ERROR),
        (
            CHECKED_IO_ERROR_INVALID_UTF8,
            crate::compiler_known_io::INVALID_UTF8_ERROR,
        ),
    ] {
        let found = builder
            .ins()
            .icmp_imm_u(IntCC::Equal, kind, i64::from(expected));
        let build = builder.create_block();
        let other = builder.create_block();
        builder.ins().brif(found, build, &[], other, &[]);
        builder.switch_to_block(build);
        store_error(&mut builder, name, report, meta, error, &mut resources)?;
        builder.ins().return_(&[]);
        builder.switch_to_block(other);
    }
    builder
        .ins()
        .trap(TrapCode::unwrap_user(RUNTIME_RETURNED_TRAP));
    builder.seal_all_blocks();
    builder.finalize(module.target_config());
    Ok((id, context))
}

/// Stores the Error of `type_name` that `report` describes at `error`.
fn store_error(
    builder: &mut FunctionBuilder,
    type_name: &str,
    report: Value,
    meta: Value,
    error: Value,
    resources: &mut LoweringResources<'_, '_>,
) -> Result<(), BackendError> {
    let pointer = resources.module.target_config().pointer_type();
    let field = |builder: &mut FunctionBuilder, ty: ClifType, field: usize| {
        let flags = cranelift_codegen::ir::MachMemFlags::trusted();
        builder.ins().load(ty, flags, report, offset(field))
    };
    let class = resources
        .program
        .classes
        .iter()
        .find(|class| class.name == type_name)
        .ok_or_else(|| malformed_mir(format!("compiler-known class `{type_name}` is missing")))?
        .clone();
    let descriptor = resources
        .program
        .error_descriptors
        .iter()
        .find(|descriptor| descriptor.type_name == type_name)
        .ok_or_else(|| {
            malformed_mir(format!(
                "compiler-known Error `{type_name}` has no descriptor"
            ))
        })?
        .id;
    let size = builder.ins().iconst(pointer, i64::from(class.layout.size));
    let align = builder.ins().iconst(pointer, i64::from(class.layout.align));
    let object = runtime_call(
        builder,
        CLASS_ALLOCATE,
        &[pointer, pointer, pointer],
        Some(pointer),
        &[resources.current_frame, size, align],
        resources,
    )?
    .ok_or_else(|| backend_failure("checked I/O Error allocation produced no result"))?;
    let message = field(builder, pointer, 2);
    store_known_property(
        builder,
        object,
        &class,
        "message",
        LoweredValue::Single(message),
        resources,
    )?;

    if type_name == crate::compiler_known_io::IO_ERROR {
        let operation = checked_io_meta_byte(builder, meta, CHECKED_IO_META_OPERATION_SHIFT);
        let operation = builder.ins().uextend(types::I32, operation);
        store_known_property(
            builder,
            object,
            &class,
            "operation",
            LoweredValue::Single(operation),
            resources,
        )?;
        let target = checked_io_meta_byte(builder, meta, CHECKED_IO_META_TARGET_SHIFT);
        let path = field(builder, pointer, 3);
        store_checked_io_payload_property(
            builder,
            object,
            &class,
            "target",
            crate::compiler_known_io::IO_TARGET,
            target,
            path,
            resources,
        )?;
        let reason = checked_io_meta_byte(builder, meta, CHECKED_IO_META_REASON_SHIFT);
        let reason = builder.ins().uextend(types::I32, reason);
        store_known_property(
            builder,
            object,
            &class,
            "reason",
            LoweredValue::Single(reason),
            resources,
        )?;
        let present = checked_io_meta_bit(builder, meta, CHECKED_IO_META_HAS_SYSTEM_CODE_SHIFT);
        let system_code = field(builder, types::I64, 4);
        store_known_property(
            builder,
            object,
            &class,
            "systemCode",
            LoweredValue::Nullable {
                present,
                payload: system_code,
            },
            resources,
        )?;
        let present =
            checked_io_meta_bit(builder, meta, CHECKED_IO_META_HAS_TRANSFERRED_COUNT_SHIFT);
        let transferred = field(builder, pointer, 7);
        let transferred = if pointer == types::I64 {
            transferred
        } else {
            builder.ins().uextend(types::I64, transferred)
        };
        store_known_property(
            builder,
            object,
            &class,
            "transferredByteCount",
            LoweredValue::Nullable {
                present,
                payload: transferred,
            },
            resources,
        )?;
    } else {
        let source = checked_io_meta_byte(builder, meta, CHECKED_IO_META_TARGET_SHIFT);
        let path = field(builder, pointer, 3);
        store_checked_io_payload_property(
            builder,
            object,
            &class,
            "source",
            crate::compiler_known_io::UTF8_INPUT_SOURCE,
            source,
            path,
            resources,
        )?;
        let valid = field(builder, pointer, 5);
        let valid = if pointer == types::I64 {
            valid
        } else {
            builder.ins().uextend(types::I64, valid)
        };
        store_known_property(
            builder,
            object,
            &class,
            "validByteCount",
            LoweredValue::Single(valid),
            resources,
        )?;
        let present = checked_io_meta_bit(builder, meta, CHECKED_IO_META_HAS_INVALID_COUNT_SHIFT);
        let invalid = field(builder, pointer, 6);
        let invalid = if pointer == types::I64 {
            invalid
        } else {
            builder.ins().uextend(types::I64, invalid)
        };
        store_known_property(
            builder,
            object,
            &class,
            "invalidByteCount",
            LoweredValue::Nullable {
                present,
                payload: invalid,
            },
            resources,
        )?;
    }

    let descriptor = lower_error_descriptor_address(builder, descriptor, resources)?;
    store_lowered_to_address(
        builder,
        resources.program,
        mir::Type::ERROR,
        error,
        LoweredValue::Nullable {
            present: object,
            payload: descriptor,
        },
        pointer,
    )
}

#[allow(clippy::too_many_arguments)]
fn store_checked_io_payload_property(
    builder: &mut FunctionBuilder,
    object: Value,
    class: &mir::Class,
    property_name: &str,
    enum_name: &str,
    tag: Value,
    path: Value,
    resources: &mut LoweringResources<'_, '_>,
) -> Result<(), BackendError> {
    let property = class
        .properties
        .iter()
        .find(|property| property.name == property_name)
        .ok_or_else(|| {
            malformed_mir(format!("class `{}` has no `${property_name}`", class.name))
        })?;
    let mir::Type::PayloadEnum(payload) = property.ty else {
        return Err(malformed_mir(format!(
            "compiler-known `${property_name}` is not a payload enum"
        )));
    };
    let definition = resources
        .program
        .enums
        .iter()
        .find(|definition| definition.name == enum_name)
        .ok_or_else(|| malformed_mir(format!("compiler-known enum `{enum_name}` is missing")))?
        .clone();
    if definition.id != payload.id {
        return Err(malformed_mir(
            "compiler-known payload enum identity changed",
        ));
    }
    let address = lower_property_address_from_value(builder, object, property.id, resources)?;
    let pointer = resources.module.target_config().pointer_type();
    zero_inline_bytes(builder, address, payload.size, pointer);
    let tag_type = clif_tag_type(definition.layout.tag_width)?;
    let tag = if tag_type == types::I8 {
        tag
    } else {
        builder.ins().uextend(tag_type, tag)
    };
    builder.ins().store(
        cranelift_codegen::ir::MachMemFlags::trusted(),
        tag,
        address,
        definition.layout.tag_offset as i32,
    );
    let file_case = definition
        .cases
        .first()
        .filter(|case| case.name == "File")
        .ok_or_else(|| malformed_mir("compiler-known I/O enum has no leading File case"))?;
    let field = definition
        .layout
        .cases
        .get(file_case.id.index)
        .and_then(|layout| layout.fields.first())
        .ok_or_else(|| malformed_mir("compiler-known File case has no path field"))?;
    // The runtime reports one string for every string-carrying target (a
    // path or a program), so all of them must share the File path slot.
    if definition.layout.cases.iter().any(|layout| {
        layout.fields.len() > 1
            || layout
                .fields
                .first()
                .is_some_and(|other| other.offset != field.offset)
    }) {
        return Err(malformed_mir(
            "compiler-known I/O string cases do not share the path slot",
        ));
    }
    builder.ins().store(
        cranelift_codegen::ir::MachMemFlags::trusted(),
        path,
        address,
        field.offset as i32,
    );
    Ok(())
}

fn checked_io_meta_byte(builder: &mut FunctionBuilder, meta: Value, shift: u32) -> Value {
    let shifted = builder.ins().ushr_imm_u(meta, i64::from(shift));
    let masked = builder.ins().band_imm_u(shifted, 0xff);
    builder.ins().ireduce(types::I8, masked)
}

fn checked_io_meta_bit(builder: &mut FunctionBuilder, meta: Value, shift: u32) -> Value {
    let shifted = builder.ins().ushr_imm_u(meta, i64::from(shift));
    let masked = builder.ins().band_imm_u(shifted, 1);
    let bit = builder.ins().ireduce(types::I8, masked);
    builder.ins().uextend(types::I64, bit)
}

#[cfg(test)]
mod tests {
    use cranelift_object::object::{File, Object, ObjectSection, ObjectSymbol, RelocationTarget};

    /// Every operation of a program shares the code that builds its error.
    #[test]
    fn an_io_operation_does_not_repeat_how_an_error_is_built() {
        let source = r#"function main(): void { echo "a"; echo "b"; echo "c"; echo "d"; }"#;
        let program = crate::lower_source_to_mir("errors.doria", source).unwrap();
        let object = super::lower_mir_to_object(&program).unwrap();
        let file = File::parse(&*object).unwrap();
        let calls = |name: &str| {
            let relocations = file.sections().flat_map(|section| section.relocations());
            let targets = relocations.filter_map(|(_, relocation)| match relocation.target() {
                RelocationTarget::Symbol(symbol) => file.symbol_by_index(symbol).ok(),
                _ => None,
            });
            targets
                .filter(|symbol| symbol.name().is_ok_and(|found| found.contains(name)))
                .count()
        };
        assert_eq!(calls("__doria_io_error"), 4);
        // One for each of the two classes.
        assert_eq!(calls(super::CLASS_ALLOCATE), 2);
    }
}
