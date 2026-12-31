//! The operations of a shared control block, written into the program.
//!
//! The runtime owns every shared operation, and each one is a load, a count
//! and a test. A call hides that from the optimizer, which then has to keep
//! an object that nothing keeps, and to read its address again after every
//! step. Each operation a program uses is therefore defined once as an
//! internal function of the program's module, and the optimizer decides
//! where to inline it. An operation that has to panic calls the runtime's
//! own version, which makes the same test and reports the failure.
//!
//! An object constructed for its control block is stored right after it, in
//! one allocation. The block then records no address for it, because a block
//! that stores its own address looks kept to the optimizer.
//!
//! [`shared_control_type`] is the one description of the block, and a test
//! holds it to the runtime's own.

use super::declarations::Item;
use super::*;
use crate::native_abi::{
    SHARED_ACQUIRE, SHARED_ALLOCATE, SHARED_CREATE, SHARED_CREATE_WEAK, SHARED_FREE, SHARED_RETAIN,
    WRITABLE_SHARED_ACQUIRE, WRITABLE_SHARED_ACQUIRE_READONLY_ACCESS,
    WRITABLE_SHARED_ACQUIRE_WRITABLE_ACCESS, WRITABLE_SHARED_CREATE, WRITABLE_SHARED_CREATE_WEAK,
    WRITABLE_SHARED_RETAIN,
};

/// The two disjoint families of shared ownership (Decision 0106).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) enum Family {
    Readonly,
    Writable,
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Create,
    Retain,
    CreateWeak,
    Acquire,
    AcquireReadonlyAccess,
    AcquireWritableAccess,
    Release,
    ReleaseWeak,
    ReleaseReadonlyAccess,
    ReleaseWritableAccess,
    Payload,
    Descriptor,
}

#[derive(Clone, Copy)]
pub(super) enum Field {
    Strong,
    Weak,
    ReadonlyAccesses,
    WritableAccess,
    /// The address of a payload with an allocation of its own, or null for one
    /// stored after the block. [`Definition::payload`] reads either.
    SeparatePayload,
    Descriptor,
    Drop,
}

impl Family {
    /// The family whose control block `symbol` creates.
    pub(super) fn created_by(symbol: &str) -> Result<Self, BackendError> {
        match operation(symbol) {
            Some((_, family, Operation::Create)) => Ok(family),
            _ => Err(malformed_mir("shared construction names another operation")),
        }
    }

    /// Where an object constructed for its control block begins.
    pub(super) fn payload_offset(self, target_data: &TargetData) -> u64 {
        // Mirrors the runtime: the end of the block, rounded up to the
        // alignment every allocation has.
        let word = u64::from(target_data.get_pointer_byte_size(None));
        let words = match self {
            Self::Readonly => 5,
            Self::Writable => 7,
        };
        (words * word).next_multiple_of(2 * word)
    }

    pub(super) fn field(self, field: Field) -> u32 {
        let after_accesses = match self {
            Self::Readonly => 2,
            Self::Writable => 4,
        };
        match field {
            Field::Strong => 0,
            Field::Weak => 1,
            Field::ReadonlyAccesses => 2,
            Field::WritableAccess => 3,
            Field::SeparatePayload => after_accesses,
            Field::Descriptor => after_accesses + 1,
            Field::Drop => after_accesses + 2,
        }
    }
}

/// Every operation, by the symbol of the runtime's own version.
const OPERATIONS: [(&str, Family, Operation); 21] = [
    (SHARED_CREATE, Family::Readonly, Operation::Create),
    (SHARED_RETAIN, Family::Readonly, Operation::Retain),
    (SHARED_CREATE_WEAK, Family::Readonly, Operation::CreateWeak),
    (SHARED_ACQUIRE, Family::Readonly, Operation::Acquire),
    (SHARED_RELEASE, Family::Readonly, Operation::Release),
    (
        SHARED_RELEASE_WEAK,
        Family::Readonly,
        Operation::ReleaseWeak,
    ),
    (SHARED_PAYLOAD, Family::Readonly, Operation::Payload),
    (
        SHARED_PAYLOAD_DESCRIPTOR,
        Family::Readonly,
        Operation::Descriptor,
    ),
    (WRITABLE_SHARED_CREATE, Family::Writable, Operation::Create),
    (WRITABLE_SHARED_RETAIN, Family::Writable, Operation::Retain),
    (
        WRITABLE_SHARED_CREATE_WEAK,
        Family::Writable,
        Operation::CreateWeak,
    ),
    (
        WRITABLE_SHARED_ACQUIRE,
        Family::Writable,
        Operation::Acquire,
    ),
    (
        WRITABLE_SHARED_ACQUIRE_READONLY_ACCESS,
        Family::Writable,
        Operation::AcquireReadonlyAccess,
    ),
    (
        WRITABLE_SHARED_ACQUIRE_WRITABLE_ACCESS,
        Family::Writable,
        Operation::AcquireWritableAccess,
    ),
    (
        WRITABLE_SHARED_RELEASE,
        Family::Writable,
        Operation::Release,
    ),
    (
        WRITABLE_SHARED_RELEASE_WEAK,
        Family::Writable,
        Operation::ReleaseWeak,
    ),
    (
        WRITABLE_SHARED_RELEASE_READONLY_ACCESS,
        Family::Writable,
        Operation::ReleaseReadonlyAccess,
    ),
    (
        WRITABLE_SHARED_RELEASE_WRITABLE_ACCESS,
        Family::Writable,
        Operation::ReleaseWritableAccess,
    ),
    (
        WRITABLE_SHARED_PAYLOAD_DESCRIPTOR,
        Family::Writable,
        Operation::Descriptor,
    ),
    (
        WRITABLE_SHARED_READONLY_PAYLOAD,
        Family::Writable,
        Operation::Payload,
    ),
    (
        WRITABLE_SHARED_WRITABLE_PAYLOAD,
        Family::Writable,
        Operation::Payload,
    ),
];

pub(super) fn operation(symbol: &str) -> Option<(&'static str, Family, Operation)> {
    (OPERATIONS.iter().copied()).find(|(operation, ..)| *operation == symbol)
}

impl Operation {
    /// How many pointers it takes: the frame of its caller when it can panic
    /// or run code of the program, and the control block, or what a new one
    /// holds.
    fn parameters(self) -> usize {
        match self {
            Self::Create => 4,
            Self::Payload | Self::Descriptor | Self::ReleaseWeak => 1,
            _ => 2,
        }
    }

    /// Whether it gives a pointer back.
    fn returns(self) -> bool {
        !matches!(
            self,
            Self::Release
                | Self::ReleaseWeak
                | Self::ReleaseReadonlyAccess
                | Self::ReleaseWritableAccess
        )
    }
}

pub(super) fn declare_operation<'ctx>(
    context: &'ctx Context,
    module: &Module<'ctx>,
    symbol: &str,
) -> Result<FunctionValue<'ctx>, BackendError> {
    let (.., operation) = operation(symbol)
        .ok_or_else(|| malformed_mir("an unknown shared operation has no function"))?;
    let (_, name) = symbol
        .trim_start_matches("dr_")
        .split_once('_')
        .ok_or_else(|| backend_failure("shared operation has no version"))?;
    let pointer = context.ptr_type(AddressSpace::default());
    let params = vec![pointer.into(); operation.parameters()];
    let ty = match operation.returns() {
        true => pointer.fn_type(&params, false),
        false => context.void_type().fn_type(&params, false),
    };
    Ok(module.add_function(&format!("__doria_{name}"), ty, Some(Linkage::Internal)))
}

pub(super) fn declare_initialize<'ctx>(
    context: &'ctx Context,
    module: &Module<'ctx>,
    family: Family,
) -> FunctionValue<'ctx> {
    let name = match family {
        Family::Readonly => "__doria_shared_initialize",
        Family::Writable => "__doria_writable_shared_initialize",
    };
    let pointer = context.ptr_type(AddressSpace::default());
    let ty = (context.void_type()).fn_type(&[pointer.into(); 3], false);
    module.add_function(name, ty, Some(Linkage::Internal))
}

/// Mirrors `#[repr(C)] DrSharedControlV1` and `DrWritableSharedControlV1`.
pub(super) fn shared_control_type<'ctx>(
    context: &'ctx Context,
    target_data: &TargetData,
    family: Family,
) -> StructType<'ctx> {
    let word = context.ptr_sized_int_type(target_data, None);
    let pointer = context.ptr_type(AddressSpace::default());
    let mut fields: Vec<BasicTypeEnum<'ctx>> = vec![word.into(), word.into()];
    if family == Family::Writable {
        fields.push(word.into());
        fields.push(context.i8_type().into());
    }
    fields.extend([BasicTypeEnum::from(pointer); 3]);
    context.struct_type(&fields, false)
}

/// Tells the optimizer which runtime functions allocate and free, as a C
/// compiler knows `malloc` and `free`. It can then drop an object that is
/// only written and freed.
pub(super) fn describe_allocator(context: &Context, name: &str, function: FunctionValue<'_>) {
    const ALLOCATES: u64 = 1;
    const FREES: u64 = 1 << 2;
    const UNINITIALIZED: u64 = 1 << 3;
    const ZEROED: u64 = 1 << 4;
    let (kind, size, family) = match name {
        CLASS_ALLOCATE => (ALLOCATES | ZEROED, Some(1_u64), "doria.class"),
        CLASS_FREE => (FREES, None, "doria.class"),
        SHARED_ALLOCATE => (ALLOCATES | UNINITIALIZED, Some(1), "doria.shared"),
        SHARED_FREE => (FREES, None, "doria.shared"),
        _ => return,
    };
    let attribute = |name: &str, value| {
        let id = inkwell::attributes::Attribute::get_named_enum_kind_id(name);
        context.create_enum_attribute(id, value)
    };
    function.add_attribute(AttributeLoc::Function, attribute("allockind", kind));
    function.add_attribute(
        AttributeLoc::Function,
        context.create_string_attribute("alloc-family", family),
    );
    match size {
        Some(parameter) => {
            // The low half would name an element count, which there is none of.
            let size = (parameter << 32) | u64::from(u32::MAX);
            function.add_attribute(AttributeLoc::Function, attribute("allocsize", size));
            function.add_attribute(AttributeLoc::Return, attribute("noalias", 0));
        }
        None => {
            // A free always returns, keeps no pointer and touches only the
            // freed block and the allocator's own memory.
            const ARGUMENT_MEMORY: u64 = 0b0011;
            const ALLOCATOR_MEMORY: u64 = 0b1100;
            for (name, value) in [
                ("nounwind", 0),
                ("willreturn", 0),
                ("memory", ARGUMENT_MEMORY | ALLOCATOR_MEMORY),
            ] {
                function.add_attribute(AttributeLoc::Function, attribute(name, value));
            }
            for name in ["allocptr", "nocapture"] {
                function.add_attribute(AttributeLoc::Param(0), attribute(name, 0));
            }
        }
    }
}

/// Builds one operation's function.
struct Definition<'a, 'ctx, 'lowerer> {
    lowerer: &'a FunctionLowerer<'ctx, 'lowerer>,
    builder: Builder<'ctx>,
    function: FunctionValue<'ctx>,
    layout: StructType<'ctx>,
    family: Family,
}

impl<'ctx> FunctionLowerer<'ctx, '_> {
    /// The program's own version of a shared operation; `None` for every
    /// other runtime function.
    pub(super) fn shared_operation(
        &self,
        symbol: &str,
    ) -> Result<Option<FunctionValue<'ctx>>, BackendError> {
        operation(symbol)
            .map(|(symbol, ..)| self.declarations.item(Item::SharedOperation(symbol)))
            .transpose()
    }

    pub(super) fn define_shared_operation(
        &self,
        function: FunctionValue<'ctx>,
        symbol: &str,
    ) -> Result<(), BackendError> {
        let (_, family, operation) = operation(symbol)
            .ok_or_else(|| malformed_mir("an unknown shared operation has no function"))?;
        self.definition(function, family)?.define(symbol, operation)
    }

    pub(super) fn define_shared_initialize(
        &self,
        function: FunctionValue<'ctx>,
        family: Family,
    ) -> Result<(), BackendError> {
        let definition = self.definition(function, family)?;
        definition.initialize(
            definition.parameter(0)?,
            definition.pointer_type().const_null(),
            definition.parameter(1)?,
            definition.parameter(2)?,
        )?;
        build(definition.builder.build_return(None))?;
        Ok(())
    }

    fn definition(
        &self,
        function: FunctionValue<'ctx>,
        family: Family,
    ) -> Result<Definition<'_, 'ctx, '_>, BackendError> {
        let builder = self.context.create_builder();
        builder.position_at_end(self.entry_block);
        Ok(Definition {
            lowerer: self,
            builder,
            function,
            layout: shared_control_type(self.context, self.target_data, family),
            family,
        })
    }

    /// Allocates a control block, and the object after it, for an object that
    /// is about to be constructed. Returns the object's storage.
    pub(super) fn allocate_shared_object(
        &self,
        family: Family,
        object_size: u32,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        let word = self.context.ptr_sized_int_type(self.target_data, None);
        let offset = family.payload_offset(self.target_data);
        let size = word.const_int(offset + u64::from(object_size), false);
        let control = self.allocate_shared(&self.builder, self.current_frame, size)?;
        self.storage_offset(&self.builder, control, offset as i64)
    }

    /// Fills in the control block before a constructed object, which gives
    /// the object its first strong reference.
    pub(super) fn own_shared_object(
        &self,
        family: Family,
        object: PointerValue<'ctx>,
        descriptor: PointerValue<'ctx>,
        class: crate::class_layout::ClassId,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        let offset = family.payload_offset(self.target_data);
        let control = self.storage_offset(&self.builder, object, -(offset as i64))?;
        let function = self.declarations.item(Item::SharedInitialize(family))?;
        let drop = self.declarations.item(Item::ClassContentsDrop(class))?;
        build(self.builder.build_call(
            function,
            &[
                control.into(),
                descriptor.into(),
                drop.as_global_value().as_pointer_value().into(),
            ],
            "",
        ))?;
        Ok(control)
    }

    fn allocate_shared(
        &self,
        builder: &Builder<'ctx>,
        frame: PointerValue<'ctx>,
        size: IntValue<'ctx>,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        let pointer = self.context.ptr_type(AddressSpace::default());
        let word = self.context.ptr_sized_int_type(self.target_data, None);
        let allocate = self.runtime_function(
            SHARED_ALLOCATE,
            &[pointer.into(), word.into()],
            Some(pointer.into()),
        );
        Ok(
            build(builder.build_call(allocate, &[frame.into(), size.into()], "shared.control"))?
                .try_as_basic_value()
                .basic()
                .ok_or_else(|| backend_failure("shared allocation produced no result"))?
                .into_pointer_value(),
        )
    }

    fn storage_offset(
        &self,
        builder: &Builder<'ctx>,
        address: PointerValue<'ctx>,
        offset: i64,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        let word = self.context.ptr_sized_int_type(self.target_data, None);
        let offset = word.const_int(offset as u64, true);
        // SAFETY: callers move between a control block and the object stored
        // after it, which are one allocation, or discard the result.
        build(unsafe {
            builder.build_gep(self.context.i8_type(), address, &[offset], "shared.storage")
        })
    }
}

/// The construction a shared owner takes directly: the class expression that
/// creates the object, the class it creates, and the interface table of an
/// owner that sees it through an interface. `None` for an object that existed
/// before, whose address may be in use, and for one the runtime creates.
pub(super) fn direct_construction<'a>(
    program: &mir::Program,
    value: &'a mir::Rvalue,
) -> Option<(
    &'a mir::ClassExpression,
    crate::class_layout::ClassId,
    Option<mir::InterfaceVtableId>,
)> {
    let (expression, vtable) = match value {
        mir::Rvalue::Class(expression) => (expression, None),
        mir::Rvalue::Interface(expression) => match &expression.value {
            mir::InterfaceValue::FromClass { object, vtable } => (&**object, Some(*vtable)),
            _ => return None,
        },
        _ => return None,
    };
    let mut created = expression;
    while let mir::ClassExpression::Upcast { value, .. } = created {
        created = value;
    }
    let mir::ClassExpression::New { concrete_class, .. } = created else {
        return None;
    };
    let mut phase = Some(*concrete_class);
    while let Some(class) = phase {
        let definition = program.classes.get(class.0)?;
        if definition.runtime_payload.is_some() || definition.inline_copy_type().is_some() {
            return None;
        }
        phase = definition.parent;
    }
    Some((expression, *concrete_class, vtable))
}

impl<'ctx> Definition<'_, 'ctx, '_> {
    fn define(&self, symbol: &str, operation: Operation) -> Result<(), BackendError> {
        // The control block is the last argument of every operation but
        // creation; the frame, when an operation takes one, is the first.
        let control = self.parameter(self.function.count_params() - 1)?;
        match operation {
            Operation::Create => return self.create(),
            Operation::Payload => {
                let payload = self.payload(control)?;
                return self.returns(payload);
            }
            Operation::Descriptor => {
                let descriptor = self.pointer(control, Field::Descriptor)?;
                return self.returns(descriptor);
            }
            Operation::Retain => self.claim(symbol, control, Field::Strong)?,
            Operation::CreateWeak => self.claim(symbol, control, Field::Weak)?,
            Operation::Acquire => {
                let owned = self.is_nonzero(self.count(control, Field::Strong)?)?;
                self.otherwise(owned, |this| this.returns(this.pointer_type().const_null()))?;
                self.claim(symbol, control, Field::Strong)?;
            }
            Operation::AcquireReadonlyAccess => {
                self.require_free(symbol, control, Field::WritableAccess)?;
                self.claim(symbol, control, Field::ReadonlyAccesses)?;
                self.claim(symbol, control, Field::Strong)?;
            }
            Operation::AcquireWritableAccess => {
                self.require_free(symbol, control, Field::ReadonlyAccesses)?;
                self.require_free(symbol, control, Field::WritableAccess)?;
                self.claim(symbol, control, Field::Strong)?;
                self.store(control, Field::WritableAccess, self.access(true).into())?;
            }
            Operation::Release => return self.release(control),
            Operation::ReleaseReadonlyAccess => {
                self.unclaim(control, Field::ReadonlyAccesses)?;
                return self.release(control);
            }
            Operation::ReleaseWritableAccess => {
                self.store(control, Field::WritableAccess, self.access(false).into())?;
                return self.release(control);
            }
            Operation::ReleaseWeak => {
                let remaining = self.unclaim(control, Field::Weak)?;
                // A drop still recorded has an owner, or its release is under
                // way and frees the control block.
                let unclaimed = self.is_zero(remaining)?;
                self.when(unclaimed, |this| {
                    let drop = this.pointer(control, Field::Drop)?;
                    let gone = build(this.builder.build_is_null(drop, "shared.payload.gone"))?;
                    this.when(gone, |this| this.free(control))
                })?;
                build(self.builder.build_return(None))?;
                return Ok(());
            }
        }
        self.returns(control)
    }

    fn create(&self) -> Result<(), BackendError> {
        let size = self
            .layout
            .size_of()
            .ok_or_else(|| backend_failure("the shared control block has no size"))?;
        let control = self
            .lowerer
            .allocate_shared(&self.builder, self.parameter(0)?, size)?;
        self.initialize(
            control,
            self.parameter(1)?,
            self.parameter(2)?,
            self.parameter(3)?,
        )?;
        self.returns(control)
    }

    fn initialize(
        &self,
        control: PointerValue<'ctx>,
        payload: PointerValue<'ctx>,
        descriptor: PointerValue<'ctx>,
        drop: PointerValue<'ctx>,
    ) -> Result<(), BackendError> {
        let word = self.word_type();
        self.store(control, Field::Strong, word.const_int(1, false).into())?;
        self.store(control, Field::Weak, word.const_zero().into())?;
        if self.family == Family::Writable {
            self.store(control, Field::ReadonlyAccesses, word.const_zero().into())?;
            self.store(control, Field::WritableAccess, self.access(false).into())?;
        }
        self.store(control, Field::SeparatePayload, payload.into())?;
        self.store(control, Field::Descriptor, descriptor.into())?;
        self.store(control, Field::Drop, drop.into())
    }

    fn release(&self, control: PointerValue<'ctx>) -> Result<(), BackendError> {
        let remaining = self.unclaim(control, Field::Strong)?;
        let last = self.is_zero(remaining)?;
        self.when(last, |this| {
            // Destroying the payload can release the last weak reference. The
            // drop stays recorded until then, which keeps the control block
            // alive.
            let pointer = this.pointer_type();
            let drop = this.pointer(control, Field::Drop)?;
            let payload = this.payload(control)?;
            build(
                this.builder.build_indirect_call(
                    this.lowerer
                        .context
                        .void_type()
                        .fn_type(&[pointer.into(), pointer.into()], false),
                    drop,
                    &[this.parameter(0)?.into(), payload.into()],
                    "shared.drop",
                ),
            )?;
            this.store(control, Field::Drop, pointer.const_null().into())?;
            let unobserved = this.is_zero(this.count(control, Field::Weak)?)?;
            this.when(unobserved, |this| this.free(control))
        })?;
        build(self.builder.build_return(None))?;
        Ok(())
    }

    /// Adds one to a count, or lets the runtime report that it is full.
    fn claim(
        &self,
        symbol: &str,
        control: PointerValue<'ctx>,
        field: Field,
    ) -> Result<(), BackendError> {
        let next = build(self.builder.build_int_add(
            self.count(control, field)?,
            self.word_type().const_int(1, false),
            "shared.claimed",
        ))?;
        let fits = self.is_nonzero(next)?;
        self.otherwise(fits, |this| this.fail(symbol))?;
        self.store(control, field, next.into())
    }

    fn unclaim(
        &self,
        control: PointerValue<'ctx>,
        field: Field,
    ) -> Result<IntValue<'ctx>, BackendError> {
        let remaining = build(self.builder.build_int_sub(
            self.count(control, field)?,
            self.word_type().const_int(1, false),
            "shared.remaining",
        ))?;
        self.store(control, field, remaining.into())?;
        Ok(remaining)
    }

    fn require_free(
        &self,
        symbol: &str,
        control: PointerValue<'ctx>,
        field: Field,
    ) -> Result<(), BackendError> {
        let free = self.is_zero(self.count(control, field)?)?;
        self.otherwise(free, |this| this.fail(symbol))
    }

    /// Calls the runtime's version of this operation where it must panic.
    fn fail(&self, symbol: &str) -> Result<(), BackendError> {
        let pointer = self.pointer_type();
        let call = self.runtime(
            symbol,
            &[pointer.into(), pointer.into()],
            Some(pointer.into()),
            &[self.parameter(0)?.into(), self.parameter(1)?.into()],
        )?;
        for (location, name) in [
            (AttributeLoc::Function, "cold"),
            (AttributeLoc::Function, "noreturn"),
            (AttributeLoc::Param(1), "nocapture"),
        ] {
            let kind = inkwell::attributes::Attribute::get_named_enum_kind_id(name);
            call.add_attribute(
                location,
                self.lowerer.context.create_enum_attribute(kind, 0),
            );
        }
        build(self.builder.build_unreachable())?;
        Ok(())
    }

    fn free(&self, control: PointerValue<'ctx>) -> Result<(), BackendError> {
        let pointer = self.pointer_type();
        self.runtime(SHARED_FREE, &[pointer.into()], None, &[control.into()])?;
        Ok(())
    }

    /// Runs `body` when `condition` holds, then continues.
    fn when(
        &self,
        condition: IntValue<'ctx>,
        body: impl FnOnce(&Self) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        let context = self.lowerer.context;
        let taken = context.append_basic_block(self.function, "shared.taken");
        let next = context.append_basic_block(self.function, "shared.next");
        build(
            self.builder
                .build_conditional_branch(condition, taken, next),
        )?;
        self.builder.position_at_end(taken);
        body(self)?;
        build(self.builder.build_unconditional_branch(next))?;
        self.builder.position_at_end(next);
        Ok(())
    }

    /// Leaves the function through `exit` unless `condition` holds.
    fn otherwise(
        &self,
        condition: IntValue<'ctx>,
        exit: impl FnOnce(&Self) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        let context = self.lowerer.context;
        let next = context.append_basic_block(self.function, "shared.next");
        let left = context.append_basic_block(self.function, "shared.left");
        build(self.builder.build_conditional_branch(condition, next, left))?;
        self.builder.position_at_end(left);
        exit(self)?;
        self.builder.position_at_end(next);
        Ok(())
    }

    fn runtime(
        &self,
        symbol: &str,
        params: &[BasicMetadataTypeEnum<'ctx>],
        result: Option<BasicTypeEnum<'ctx>>,
        values: &[BasicMetadataValueEnum<'ctx>],
    ) -> Result<inkwell::values::CallSiteValue<'ctx>, BackendError> {
        let function = self.lowerer.runtime_function(symbol, params, result);
        build(self.builder.build_call(function, values, ""))
    }

    fn returns(&self, value: PointerValue<'ctx>) -> Result<(), BackendError> {
        build(self.builder.build_return(Some(&value)))?;
        Ok(())
    }

    fn parameter(&self, index: u32) -> Result<PointerValue<'ctx>, BackendError> {
        self.function
            .get_nth_param(index)
            .map(BasicValueEnum::into_pointer_value)
            .ok_or_else(|| malformed_mir("shared operation is missing an argument"))
    }

    fn address(
        &self,
        control: PointerValue<'ctx>,
        field: Field,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        build(self.builder.build_struct_gep(
            self.layout,
            control,
            self.family.field(field),
            "shared.field",
        ))
    }

    fn pointer(
        &self,
        control: PointerValue<'ctx>,
        field: Field,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        let address = self.address(control, field)?;
        Ok(build(
            self.builder
                .build_load(self.pointer_type(), address, "shared.value"),
        )?
        .into_pointer_value())
    }

    /// The object the block owns, wherever it is stored.
    fn payload(&self, control: PointerValue<'ctx>) -> Result<PointerValue<'ctx>, BackendError> {
        let recorded = self.pointer(control, Field::SeparatePayload)?;
        let offset = self.family.payload_offset(self.lowerer.target_data);
        let own = self
            .lowerer
            .storage_offset(&self.builder, control, offset as i64)?;
        let stored_here = build(self.builder.build_is_null(recorded, "shared.stored_here"))?;
        Ok(build(
            self.builder
                .build_select(stored_here, own, recorded, "shared.payload"),
        )?
        .into_pointer_value())
    }

    /// A reference count, or the byte that records a writable access.
    fn count(
        &self,
        control: PointerValue<'ctx>,
        field: Field,
    ) -> Result<IntValue<'ctx>, BackendError> {
        let ty = match field {
            Field::WritableAccess => self.lowerer.context.i8_type(),
            _ => self.word_type(),
        };
        let address = self.address(control, field)?;
        Ok(build(self.builder.build_load(ty, address, "shared.count"))?.into_int_value())
    }

    fn store(
        &self,
        control: PointerValue<'ctx>,
        field: Field,
        value: BasicValueEnum<'ctx>,
    ) -> Result<(), BackendError> {
        let address = self.address(control, field)?;
        build(self.builder.build_store(address, value))?;
        Ok(())
    }

    fn is_zero(&self, value: IntValue<'ctx>) -> Result<IntValue<'ctx>, BackendError> {
        let zero = value.get_type().const_zero();
        build(
            self.builder
                .build_int_compare(IntPredicate::EQ, value, zero, "shared.zero"),
        )
    }

    fn is_nonzero(&self, value: IntValue<'ctx>) -> Result<IntValue<'ctx>, BackendError> {
        let zero = value.get_type().const_zero();
        build(
            self.builder
                .build_int_compare(IntPredicate::NE, value, zero, "shared.nonzero"),
        )
    }

    fn access(&self, held: bool) -> IntValue<'ctx> {
        let byte = self.lowerer.context.i8_type();
        byte.const_int(u64::from(held), false)
    }

    fn word_type(&self) -> inkwell::types::IntType<'ctx> {
        self.lowerer
            .context
            .ptr_sized_int_type(self.lowerer.target_data, None)
    }

    fn pointer_type(&self) -> inkwell::types::PointerType<'ctx> {
        self.lowerer.context.ptr_type(AddressSpace::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use doria_rt as runtime;

    #[test]
    fn shared_control_layouts_match_the_runtime() {
        let machine = host_target_machine().unwrap();
        let target_data = machine.get_target_data();
        let context = Context::create();
        let readonly = [
            (Field::Strong, runtime::DR_SHARED_STRONG_OFFSET),
            (Field::Weak, runtime::DR_SHARED_WEAK_OFFSET),
            (Field::SeparatePayload, runtime::DR_SHARED_POINTER_OFFSET),
            (Field::Descriptor, runtime::DR_SHARED_DESCRIPTOR_OFFSET),
            (Field::Drop, runtime::DR_SHARED_DROP_OFFSET),
        ];
        let writable = [
            (Field::Strong, runtime::DR_WRITABLE_SHARED_STRONG_OFFSET),
            (Field::Weak, runtime::DR_WRITABLE_SHARED_WEAK_OFFSET),
            (
                Field::ReadonlyAccesses,
                runtime::DR_WRITABLE_SHARED_READONLY_ACCESSES_OFFSET,
            ),
            (
                Field::WritableAccess,
                runtime::DR_WRITABLE_SHARED_WRITABLE_ACCESS_OFFSET,
            ),
            (
                Field::SeparatePayload,
                runtime::DR_WRITABLE_SHARED_POINTER_OFFSET,
            ),
            (
                Field::Descriptor,
                runtime::DR_WRITABLE_SHARED_DESCRIPTOR_OFFSET,
            ),
            (Field::Drop, runtime::DR_WRITABLE_SHARED_DROP_OFFSET),
        ];
        for (family, fields, size, payload) in [
            (
                Family::Readonly,
                &readonly[..],
                runtime::DR_SHARED_SIZE,
                runtime::DR_SHARED_PAYLOAD_OFFSET,
            ),
            (
                Family::Writable,
                &writable[..],
                runtime::DR_WRITABLE_SHARED_SIZE,
                runtime::DR_WRITABLE_SHARED_PAYLOAD_OFFSET,
            ),
        ] {
            let layout = shared_control_type(&context, &target_data, family);
            assert_eq!(layout.count_fields() as usize, fields.len());
            for (field, offset) in fields {
                assert_eq!(
                    target_data.offset_of_element(&layout, family.field(*field)),
                    Some(*offset as u64)
                );
            }
            assert_eq!(target_data.get_store_size(&layout), size as u64);
            assert_eq!(family.payload_offset(&target_data), payload as u64);
        }
    }
}
