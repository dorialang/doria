//! The Error that a failed I/O operation throws.
//!
//! The runtime describes a failure in a report, and the program builds the
//! Error class from it. One function of the module does that for every
//! operation, so an operation costs its caller a call on the path that
//! failed instead of the construction of both classes.

use super::declarations::Item;
use super::*;

/// The fields of a report: an operation's tag and value, then the Error's
/// message, path, system code, valid, invalid and transferred byte counts,
/// and the packed description `CHECKED_IO_META_*` names.
fn report_type<'ctx>(context: &'ctx Context, target_data: &TargetData) -> StructType<'ctx> {
    let pointer = BasicTypeEnum::from(context.ptr_type(AddressSpace::default()));
    let word = BasicTypeEnum::from(context.ptr_sized_int_type(target_data, None));
    let int = BasicTypeEnum::from(context.i64_type());
    context.struct_type(
        &[int, word, pointer, pointer, int, word, word, word, int],
        false,
    )
}

fn fields<'ctx>(
    builder: &Builder<'ctx>,
    ty: StructType<'ctx>,
    report: PointerValue<'ctx>,
) -> Result<[PointerValue<'ctx>; 9], BackendError> {
    let mut fields = [report; 9];
    for (index, field) in fields.iter_mut().enumerate() {
        *field = build(builder.build_struct_gep(ty, report, index as u32, "io.report.field"))?;
    }
    Ok(fields)
}

/// Takes the caller's frame and the report, and returns the Error.
pub(super) fn declare<'ctx>(context: &'ctx Context, module: &Module<'ctx>) -> FunctionValue<'ctx> {
    let pointer = context.ptr_type(AddressSpace::default());
    let ty = error_carrier_type(context).fn_type(&[pointer.into(); 2], false);
    let function = module.add_function("__doria_io_error", ty, Some(Linkage::Internal));
    for name in ["cold", "noinline"] {
        let id = inkwell::attributes::Attribute::get_named_enum_kind_id(name);
        function.add_attribute(AttributeLoc::Function, context.create_enum_attribute(id, 0));
    }
    function
}

impl<'ctx> FunctionLowerer<'ctx, '_> {
    /// The report that every operation of the function writes. Nothing reads
    /// it after the operation's own success or failure path.
    pub(super) fn io_report(&self) -> Result<[PointerValue<'ctx>; 9], BackendError> {
        if let Some(report) = self.io_report.get() {
            return Ok(*report);
        }
        let ty = report_type(self.context, self.target_data);
        let report = self.entry_alloca(ty, "io.report")?;
        let builder = self.context.create_builder();
        match report
            .as_instruction()
            .and_then(|slot| slot.get_next_instruction())
        {
            Some(next) => builder.position_before(&next),
            None => builder.position_at_end(self.entry_block),
        }
        let report = fields(&builder, ty, report)?;
        Ok(*self.io_report.get_or_init(|| report))
    }

    /// The report with every field empty.
    pub(super) fn empty_io_report(&self) -> Result<[PointerValue<'ctx>; 9], BackendError> {
        let report = self.io_report()?;
        let ty = report_type(self.context, self.target_data);
        for (field, ty) in report.iter().zip(ty.get_field_types()) {
            build(self.builder.build_store(*field, ty.const_zero()))?;
        }
        Ok(report)
    }

    /// Where the runtime stores an Error of the program that it passes on. It
    /// checks that it does not write over another one.
    pub(super) fn emptied_error(
        &self,
        error: mir::LocalId,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        let slot = local_slot(&self.local_slots, error)?;
        let empty = error_carrier_type(self.context).const_zero();
        build(self.builder.build_store(slot, empty))?;
        Ok(slot)
    }

    /// Stores the reported Error in `error` and goes on to `failure`.
    pub(super) fn store_io_error(
        &self,
        error: mir::LocalId,
        failure: BasicBlock<'ctx>,
    ) -> Result<(), BackendError> {
        let function = self.declarations.item(Item::IoError)?;
        // The first field stands at the report's own address.
        let [report, ..] = self.io_report()?;
        let carrier = build(self.builder.build_call(
            function,
            &[self.current_frame.into(), report.into()],
            "io.error",
        ))?
        .try_as_basic_value()
        .basic()
        .ok_or_else(|| backend_failure("an I/O Error function returned nothing"))?;
        build(
            self.builder
                .build_store(local_slot(&self.local_slots, error)?, carrier),
        )?;
        build(self.builder.build_unconditional_branch(failure))?;
        Ok(())
    }

    pub(super) fn define_io_error(
        &self,
        function: FunctionValue<'ctx>,
    ) -> Result<(), BackendError> {
        let report = (function.get_nth_param(1))
            .ok_or_else(|| backend_failure("an I/O Error function has no report"))?
            .into_pointer_value();
        let ty = report_type(self.context, self.target_data);
        let report = fields(&self.builder, ty, report)?;
        let meta = build(self.builder.build_load(
            self.context.i64_type(),
            report[8],
            "checked.io.meta",
        ))?
        .into_int_value();
        let kind = self.checked_io_meta_byte(meta, CHECKED_IO_META_KIND_SHIFT)?;
        let byte = self.context.i8_type();
        let malformed = (self.context).append_basic_block(function, "checked.io.malformed-kind");
        let kinds = [
            (CHECKED_IO_ERROR_IO, crate::compiler_known_io::IO_ERROR),
            (
                CHECKED_IO_ERROR_INVALID_UTF8,
                crate::compiler_known_io::INVALID_UTF8_ERROR,
            ),
        ]
        .map(|(kind, name)| {
            let block = self.context.append_basic_block(function, name);
            (byte.const_int(u64::from(kind), false), block, name)
        });
        let cases = kinds.map(|(kind, block, _)| (kind, block));
        build(self.builder.build_switch(kind, malformed, &cases))?;
        for (_, block, name) in kinds {
            self.builder.position_at_end(block);
            self.return_io_error(name, report, meta)?;
        }
        self.builder.position_at_end(malformed);
        build(self.builder.build_unreachable())?;
        Ok(())
    }

    /// Returns the Error of `type_name` that a report describes.
    fn return_io_error(
        &self,
        type_name: &str,
        report: [PointerValue<'ctx>; 9],
        meta: IntValue<'ctx>,
    ) -> Result<(), BackendError> {
        let [_, _, message_slot, path_slot, system_code_slot, valid_count_slot, invalid_count_slot, transferred_count_slot, _] =
            report;
        let pointer = self.context.ptr_type(AddressSpace::default());
        let word = self.context.ptr_sized_int_type(self.target_data, None);
        let class = self
            .program
            .classes
            .iter()
            .find(|class| class.name == type_name)
            .ok_or_else(|| malformed_mir(format!("compiler-known class `{type_name}` is missing")))?
            .clone();
        let descriptor = self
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
        let object = self
            .call_runtime(
                CLASS_ALLOCATE,
                &[pointer.into(), word.into(), word.into()],
                Some(pointer.into()),
                &[
                    self.current_frame.into(),
                    word.const_int(u64::from(class.layout.size), false).into(),
                    word.const_int(u64::from(class.layout.align), false).into(),
                ],
            )?
            .ok_or_else(|| backend_failure("checked I/O Error allocation produced no result"))?
            .into_pointer_value();
        let message = build(
            self.builder
                .build_load(pointer, message_slot, "checked.io.message"),
        )?;
        self.store_known_property(object, &class, "message", message)?;

        if type_name == crate::compiler_known_io::IO_ERROR {
            let operation = self.checked_io_meta_byte(meta, CHECKED_IO_META_OPERATION_SHIFT)?;
            let operation = build(self.builder.build_int_z_extend(
                operation,
                self.context.i32_type(),
                "checked.io.operation",
            ))?;
            self.store_known_property(object, &class, "operation", operation.into())?;
            let target = self.checked_io_meta_byte(meta, CHECKED_IO_META_TARGET_SHIFT)?;
            let path = build(
                self.builder
                    .build_load(pointer, path_slot, "checked.io.path"),
            )?
            .into_pointer_value();
            self.store_checked_io_payload_property(
                object,
                &class,
                "target",
                crate::compiler_known_io::IO_TARGET,
                target,
                path,
            )?;
            let reason = self.checked_io_meta_byte(meta, CHECKED_IO_META_REASON_SHIFT)?;
            let reason = build(self.builder.build_int_z_extend(
                reason,
                self.context.i32_type(),
                "checked.io.reason",
            ))?;
            self.store_known_property(object, &class, "reason", reason.into())?;
            let present = self.checked_io_meta_bit(meta, CHECKED_IO_META_HAS_SYSTEM_CODE_SHIFT)?;
            let system_code = build(self.builder.build_load(
                self.context.i64_type(),
                system_code_slot,
                "checked.io.system-code",
            ))?;
            let nullable = self.nullable_value(present, system_code)?;
            self.store_known_property(object, &class, "systemCode", nullable.into())?;
            let present =
                self.checked_io_meta_bit(meta, CHECKED_IO_META_HAS_TRANSFERRED_COUNT_SHIFT)?;
            let transferred = build(self.builder.build_load(
                word,
                transferred_count_slot,
                "checked.io.transferred-count",
            ))?
            .into_int_value();
            let transferred = if word.get_bit_width() == 64 {
                transferred
            } else {
                build(self.builder.build_int_z_extend(
                    transferred,
                    self.context.i64_type(),
                    "checked.io.transferred-count.i64",
                ))?
            };
            let nullable = self.nullable_value(present, transferred.into())?;
            self.store_known_property(object, &class, "transferredByteCount", nullable.into())?;
        } else {
            let source = self.checked_io_meta_byte(meta, CHECKED_IO_META_TARGET_SHIFT)?;
            let path = build(
                self.builder
                    .build_load(pointer, path_slot, "checked.io.path"),
            )?
            .into_pointer_value();
            self.store_checked_io_payload_property(
                object,
                &class,
                "source",
                crate::compiler_known_io::UTF8_INPUT_SOURCE,
                source,
                path,
            )?;
            let valid = build(self.builder.build_load(
                word,
                valid_count_slot,
                "checked.io.valid-count",
            ))?
            .into_int_value();
            let valid = if word.get_bit_width() == 64 {
                valid
            } else {
                build(self.builder.build_int_z_extend(
                    valid,
                    self.context.i64_type(),
                    "checked.io.valid-count.i64",
                ))?
            };
            self.store_known_property(object, &class, "validByteCount", valid.into())?;
            let present =
                self.checked_io_meta_bit(meta, CHECKED_IO_META_HAS_INVALID_COUNT_SHIFT)?;
            let invalid = build(self.builder.build_load(
                word,
                invalid_count_slot,
                "checked.io.invalid-count",
            ))?
            .into_int_value();
            let invalid = if word.get_bit_width() == 64 {
                invalid
            } else {
                build(self.builder.build_int_z_extend(
                    invalid,
                    self.context.i64_type(),
                    "checked.io.invalid-count.i64",
                ))?
            };
            let nullable = self.nullable_value(present, invalid.into())?;
            self.store_known_property(object, &class, "invalidByteCount", nullable.into())?;
        }

        let carrier = self.error_value(object, self.error_descriptor_address(descriptor)?)?;
        build(self.builder.build_return(Some(&carrier)))?;
        Ok(())
    }

    fn store_checked_io_payload_property(
        &self,
        object: PointerValue<'ctx>,
        class: &mir::Class,
        property_name: &str,
        enum_name: &str,
        tag: IntValue<'ctx>,
        path: PointerValue<'ctx>,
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
        let definition = self
            .program
            .enums
            .iter()
            .find(|definition| definition.name == enum_name)
            .ok_or_else(|| {
                malformed_mir(format!("compiler-known enum `{enum_name}` is missing"))
            })?;
        if definition.id != payload.id {
            return Err(malformed_mir(
                "compiler-known payload enum identity changed",
            ));
        }
        let address = self.lower_property_address_from_value(object, property.id)?;
        self.zero_payload_bytes(address, payload, false)?;
        let tag_type = match definition.layout.tag_width {
            1 => self.context.i8_type(),
            2 => self.context.i16_type(),
            4 => self.context.i32_type(),
            _ => return Err(malformed_mir("payload enum tag has unsupported width")),
        };
        let tag = if tag.get_type() == tag_type {
            tag
        } else {
            build(
                self.builder
                    .build_int_z_extend(tag, tag_type, "checked.io.payload.tag"),
            )?
        };
        let tag_address = self.byte_offset(
            address,
            definition.layout.tag_offset,
            "checked.io.payload.tag-address",
        )?;
        build(self.builder.build_store(tag_address, tag))?;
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
        build(self.builder.build_store(
            self.byte_offset(address, field.offset, "checked.io.payload.path")?,
            path,
        ))?;
        Ok(())
    }

    fn checked_io_meta_byte(
        &self,
        meta: IntValue<'ctx>,
        shift: u32,
    ) -> Result<IntValue<'ctx>, BackendError> {
        let shifted = build(self.builder.build_right_shift(
            meta,
            self.context.i64_type().const_int(u64::from(shift), false),
            false,
            "checked.io.meta.shift",
        ))?;
        let masked = build(self.builder.build_and(
            shifted,
            self.context.i64_type().const_int(0xff, false),
            "checked.io.meta.byte",
        ))?;
        build(
            self.builder
                .build_int_truncate(masked, self.context.i8_type(), "checked.io.meta.i8"),
        )
    }

    fn checked_io_meta_bit(
        &self,
        meta: IntValue<'ctx>,
        shift: u32,
    ) -> Result<IntValue<'ctx>, BackendError> {
        let byte = self.checked_io_meta_byte(meta, shift)?;
        let bit = build(self.builder.build_and(
            byte,
            self.context.i8_type().const_int(1, false),
            "checked.io.meta.bit",
        ))?;
        build(self.builder.build_int_z_extend(
            bit,
            self.context.ptr_sized_int_type(self.target_data, None),
            "checked.io.meta.presence",
        ))
    }
}
