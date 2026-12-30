//! What a module declares: the functions, tables and records its code names.
//!
//! An item is declared, and described when its contents are part of the
//! module, the first time code or another item names it. A module therefore
//! holds what it uses, however large the program is.

use std::cell::{Cell, RefCell};

use inkwell::attributes::{Attribute, AttributeLoc};
use inkwell::context::Context;
use inkwell::module::{Linkage, Module};
use inkwell::targets::TargetData;
use inkwell::types::StructType;
use inkwell::values::{
    BasicValueEnum, FunctionValue, GlobalValue, PointerValue, StructValue, UnnamedAddress,
};
use inkwell::{AddressSpace, IntPredicate};

use super::*;
use crate::class_layout::ClassId;

pub(super) struct Declarations<'a, 'ctx> {
    context: &'ctx Context,
    module: &'a Module<'ctx>,
    target_data: &'a TargetData,
    program: &'a mir::Program,
    facts: &'a mir_validation::OptimizationFacts,
    pub(super) borrow_homes: &'a native_closure_abi::BorrowHomeIndex,
    functions: Items<FunctionValue<'ctx>>,
    class_drops: Items<FunctionValue<'ctx>>,
    collection_drops: Items<FunctionValue<'ctx>>,
    closure_drops: Items<FunctionValue<'ctx>>,
    closure_descriptors: Items<GlobalValue<'ctx>>,
    class_descriptors: Items<GlobalValue<'ctx>>,
    statics: Items<GlobalValue<'ctx>>,
    interface_vtables: Items<GlobalValue<'ctx>>,
    error_origins: Items<GlobalValue<'ctx>>,
    /// The drop functions that something names and that have no body yet.
    undefined_drops: RefCell<Vec<Drop>>,
}

/// The declared items of one kind, by their number in the program.
struct Items<T>(Vec<Cell<Option<T>>>);

impl<T: Copy> Items<T> {
    fn new(count: usize) -> Self {
        Self(vec![Cell::new(None); count])
    }

    fn get(&self, index: usize) -> Option<T> {
        self.0.get(index)?.get()
    }

    /// `index` names an item of the program, which the caller has looked up.
    fn set(&self, index: usize, item: T) {
        self.0[index].set(Some(item));
    }
}

/// A function that destroys what it is given.
#[derive(Clone, Copy)]
enum Drop {
    /// Destroys an object and frees its storage.
    Class(ClassId),
    /// Destroys an object that a shared control block stores.
    ClassContents(ClassId),
    Collection(mir::CollectionTypeId),
    ClosureEnvironment(mir::ClosureDescriptorId),
}

impl<'a, 'ctx> Declarations<'a, 'ctx> {
    pub(super) fn new(
        context: &'ctx Context,
        module: &'a Module<'ctx>,
        target_data: &'a TargetData,
        program: &'a mir::Program,
        facts: &'a mir_validation::OptimizationFacts,
        borrow_homes: &'a native_closure_abi::BorrowHomeIndex,
    ) -> Self {
        Self {
            context,
            module,
            target_data,
            program,
            facts,
            borrow_homes,
            functions: Items::new(program.functions.len()),
            class_drops: Items::new(program.classes.len()),
            collection_drops: Items::new(program.collection_types.len()),
            closure_drops: Items::new(program.closure_descriptors.len()),
            closure_descriptors: Items::new(program.closure_descriptors.len()),
            class_descriptors: Items::new(program.classes.len()),
            statics: Items::new(program.statics.len()),
            interface_vtables: Items::new(program.interface_vtables.len()),
            error_origins: Items::new(program.error_origins.len()),
            undefined_drops: RefCell::default(),
        }
    }

    pub(super) fn function(
        &self,
        id: mir::FunctionId,
    ) -> Result<FunctionValue<'ctx>, BackendError> {
        if let Some(function) = self.functions.get(id.0) {
            return Ok(function);
        }
        let function = function_in(self.program, id)?;
        let ty = function_type(self.context, self.target_data, self.program, function)?;
        let symbol = function_symbol(function);
        let value = (self.module).add_function(&symbol, ty, Some(Linkage::Internal));
        apply_function_abi_attributes(self.context, value, function)?;
        self.apply_facts(value, function);
        self.functions.set(id.0, value);
        Ok(value)
    }

    /// The declaration of `id`, if anything named the function.
    pub(super) fn named_function(&self, id: mir::FunctionId) -> Option<FunctionValue<'ctx>> {
        self.functions.get(id.0)
    }

    fn function_address(&self, id: mir::FunctionId) -> Result<PointerValue<'ctx>, BackendError> {
        Ok(self.function(id)?.as_global_value().as_pointer_value())
    }

    /// Tells LLVM what MIR has proved about the parameters of `function`.
    fn apply_facts(&self, value: FunctionValue<'ctx>, function: &mir::Function) {
        let offset = native_closure_abi::NativeCallableSignaturePlan::direct(function)
            .source_parameter_offset() as u32;
        let parameters = &self.facts.functions[function.id.0].parameters;
        for (index, facts) in parameters.iter().enumerate() {
            for (name, value_of) in [
                ("readonly", u64::from(facts.readonly)),
                ("nocapture", u64::from(facts.nocapture)),
                ("noalias", u64::from(facts.noalias)),
                ("nonnull", u64::from(facts.nonnull)),
                ("dereferenceable", u64::from(facts.dereferenceable)),
                ("align", u64::from(facts.alignment)),
            ] {
                if value_of == 0 {
                    continue;
                }
                let kind = Attribute::get_named_enum_kind_id(name);
                let value_of = if matches!(name, "dereferenceable" | "align") {
                    value_of
                } else {
                    0
                };
                value.add_attribute(
                    AttributeLoc::Param(offset + index as u32),
                    self.context.create_enum_attribute(kind, value_of),
                );
            }
        }
    }

    pub(super) fn class_drop(&self, class: ClassId) -> Result<FunctionValue<'ctx>, BackendError> {
        class_definition(self.program, class)?;
        let name = || format!("__doria_drop_class_{}", class.0);
        Ok(self.drop_function(&self.class_drops, class.0, name, Drop::Class(class)))
    }

    /// Destroys an object without freeing its storage.
    pub(super) fn class_contents_drop(&self, class: ClassId) -> FunctionValue<'ctx> {
        let name = format!("__doria_drop_contents_class_{}", class.0);
        self.module
            .get_function(&name)
            .unwrap_or_else(|| self.declare_drop(&name, Drop::ClassContents(class)))
    }

    pub(super) fn collection_drop(
        &self,
        collection: mir::CollectionTypeId,
    ) -> Result<FunctionValue<'ctx>, BackendError> {
        self.program
            .collection_types
            .get(collection.0)
            .filter(|definition| definition.id == collection)
            .ok_or_else(|| malformed_mir("collection drop glue does not exist"))?;
        let name = || format!("__doria_drop_collection_{}", collection.0);
        let drop = Drop::Collection(collection);
        Ok(self.drop_function(&self.collection_drops, collection.0, name, drop))
    }

    fn closure_drop(
        &self,
        closure: mir::ClosureDescriptorId,
    ) -> Result<FunctionValue<'ctx>, BackendError> {
        closure_descriptor_in(self.program, closure)?;
        let name = || format!("__doria_drop_closure_environment_{}", closure.0);
        let drop = Drop::ClosureEnvironment(closure);
        Ok(self.drop_function(&self.closure_drops, closure.0, name, drop))
    }

    fn drop_function(
        &self,
        items: &Items<FunctionValue<'ctx>>,
        index: usize,
        name: impl FnOnce() -> String,
        drop: Drop,
    ) -> FunctionValue<'ctx> {
        items.get(index).unwrap_or_else(|| {
            let function = self.declare_drop(&name(), drop);
            items.set(index, function);
            function
        })
    }

    fn declare_drop(&self, name: &str, drop: Drop) -> FunctionValue<'ctx> {
        let pointer = self.context.ptr_type(AddressSpace::default());
        let ty = (self.context.void_type()).fn_type(&[pointer.into(), pointer.into()], false);
        self.undefined_drops.borrow_mut().push(drop);
        (self.module).add_function(name, ty, Some(Linkage::Internal))
    }

    /// Whether something names a drop function that has no body yet.
    pub(super) fn names_undefined_drop(&self) -> bool {
        !self.undefined_drops.borrow().is_empty()
    }

    /// Defines every drop function that something names. A drop function can
    /// name others, which are defined as well.
    pub(super) fn define_drops(&self) -> Result<(), BackendError> {
        loop {
            let Some(drop) = self.undefined_drops.borrow_mut().pop() else {
                return Ok(());
            };
            match drop {
                Drop::Class(class) => self.define_class_drop(self.class_drop(class)?, class, true),
                Drop::ClassContents(class) => {
                    self.define_class_drop(self.class_contents_drop(class), class, false)
                }
                Drop::Collection(collection) => self.define_collection_drop(collection),
                Drop::ClosureEnvironment(closure) => self.define_closure_drop(closure),
            }?;
        }
    }

    /// Lowers the body of a drop function, and gives the value it destroys.
    fn drop_lowerer(
        &self,
        drop: FunctionValue<'ctx>,
        function: mir::FunctionId,
    ) -> Result<(FunctionLowerer<'ctx, '_>, PointerValue<'ctx>), BackendError> {
        let builder = self.context.create_builder();
        let entry = self.context.append_basic_block(drop, "entry");
        builder.position_at_end(entry);
        let parameter = |index| {
            drop.get_nth_param(index)
                .map(BasicValueEnum::into_pointer_value)
                .ok_or_else(|| malformed_mir("a drop function is missing a parameter"))
        };
        let lowerer = FunctionLowerer {
            active_site: Default::default(),
            nested_calls: None,
            context: self.context,
            module: self.module,
            target_data: self.target_data,
            builder,
            entry_block: entry,
            program: self.program,
            function: function_in(self.program, function)?,
            declarations: self,
            local_slots: Vec::new(),
            region_views: HashMap::default(),
            closure_environment_slots: Vec::new(),
            closure_bound_fields: HashMap::default(),
            stack_collection_iterators: HashMap::default(),
            stack_classes: HashMap::default(),
            borrowed_strings: HashSet::default(),
            handed_over: None,
            local_values: Default::default(),
            borrow_home_addresses: HashMap::default(),
            evaluated_borrow_homes: HashMap::default(),
            writable_parameter_addresses: HashMap::default(),
            blocks: Vec::new(),
            current_frame: parameter(0)?,
            return_address: None,
            checked_error_address: None,
            result_borrow_home_address: None,
            next_data_id: 0,
            defer_class_temporary_drops: false,
            deferred_class_temporary_drops: Vec::new(),
        };
        Ok((lowerer, parameter(1)?))
    }

    fn define_class_drop(
        &self,
        drop: FunctionValue<'ctx>,
        class: ClassId,
        free_storage: bool,
    ) -> Result<(), BackendError> {
        let (mut lowerer, object) = self.drop_lowerer(drop, self.program.entry)?;
        let (context, class) = (self.context, class_definition(self.program, class)?);
        if let Some(ty) = class.inline_copy_type() {
            if ty.requires_owned_cleanup() {
                let value = build(lowerer.builder.build_ptr_to_int(
                    object,
                    context.i64_type(),
                    "inline.drop.payload",
                ))?;
                lowerer.release_inline_value(value, ty)?;
            }
        } else {
            lowerer.drop_class_value_impl(object, class.id, true, free_storage)?;
        }
        build(lowerer.builder.build_return(None))?;
        Ok(())
    }

    fn define_collection_drop(
        &self,
        collection: mir::CollectionTypeId,
    ) -> Result<(), BackendError> {
        let drop = self.collection_drop(collection)?;
        let (mut lowerer, value) = self.drop_lowerer(drop, self.program.entry)?;
        lowerer.drop_collection_value(value, collection)?;
        build(lowerer.builder.build_return(None))?;
        Ok(())
    }

    fn define_closure_drop(&self, closure: mir::ClosureDescriptorId) -> Result<(), BackendError> {
        let llvm_function = self.closure_drop(closure)?;
        let (context, program, target_data) = (self.context, self.program, self.target_data);
        let descriptor = closure_descriptor_in(program, closure)?;
        let (mut lowerer, environment) =
            self.drop_lowerer(llvm_function, descriptor.entry_function)?;
        if let Some(logical_id) = descriptor.environment_layout {
            let logical = closure_environment_layout_in(program, logical_id)?.clone();
            let native = native_closure_abi::environment_layout(
                program,
                logical_id,
                target_data.get_pointer_byte_size(None),
            )?;
            for logical_index in &logical.logical_release_order {
                let field = logical
                    .fields
                    .get(*logical_index)
                    .ok_or_else(|| malformed_mir("closure drop field does not exist"))?;
                if field.storage != mir::ClosureEnvironmentStorage::Owned {
                    continue;
                }
                let layout = native
                    .fields
                    .iter()
                    .find(|layout| layout.field == field.id)
                    .ok_or_else(|| malformed_mir("native closure drop field does not exist"))?;
                let Some(bit) = layout.live_bit else {
                    continue;
                };
                let byte = build(lowerer.builder.build_load(
                    context.i8_type(),
                    lowerer.byte_offset(environment, bit / 8, "closure.live.byte")?,
                    "closure.live",
                ))?
                .into_int_value();
                let mask = context.i8_type().const_int(1_u64 << (bit % 8), false);
                let live = build(lowerer.builder.build_and(byte, mask, "closure.live.mask"))?;
                let live = build(lowerer.builder.build_int_compare(
                    IntPredicate::NE,
                    live,
                    context.i8_type().const_zero(),
                    "closure.live.test",
                ))?;
                let drop_block = context.append_basic_block(llvm_function, "closure.field.drop");
                let next = context.append_basic_block(llvm_function, "closure.field.next");
                build(
                    lowerer
                        .builder
                        .build_conditional_branch(live, drop_block, next),
                )?;
                lowerer.builder.position_at_end(drop_block);
                let address = lowerer.byte_offset(environment, layout.offset, "closure.field")?;
                lowerer.drop_value_at_address(address, field.ty)?;
                lowerer.set_environment_live_bit(environment, bit, false)?;
                build(lowerer.builder.build_unconditional_branch(next))?;
                lowerer.builder.position_at_end(next);
            }
            if descriptor.environment_placement == mir::ClosureEnvironmentPlacement::Heap {
                let pointer = context.ptr_type(AddressSpace::default());
                let _ = lowerer.call_runtime(
                    CLOSURE_ENVIRONMENT_FREE,
                    &[pointer.into()],
                    None,
                    &[environment.into()],
                )?;
            }
        }
        build(lowerer.builder.build_return(None))?;
        Ok(())
    }

    pub(super) fn closure_descriptor(
        &self,
        id: mir::ClosureDescriptorId,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        if let Some(global) = self.closure_descriptors.get(id.0) {
            return Ok(global.as_pointer_value());
        }
        let descriptor = closure_descriptor_in(self.program, id)?;
        let entry = self.function_address(descriptor.entry_function)?;
        let drop = self.closure_drop(id)?.as_global_value().as_pointer_value();
        let ty = closure_descriptor_type(self.context);
        let name = format!("__doria_closure_descriptor_{}", id.0);
        let global = self.module.add_global(ty, None, &name);
        global.set_initializer(&ty.const_named_struct(&[entry.into(), drop.into()]));
        global.set_constant(true);
        global.set_linkage(Linkage::Internal);
        self.closure_descriptors.set(id.0, global);
        Ok(global.as_pointer_value())
    }

    pub(super) fn class_descriptor(&self, id: ClassId) -> Result<PointerValue<'ctx>, BackendError> {
        if let Some(global) = self.class_descriptors.get(id.0) {
            return Ok(global.as_pointer_value());
        }
        let class = class_definition(self.program, id)?;
        let ty = class_descriptor_type(self.context, self.target_data);
        let name = format!("__doria_class_descriptor_{}", id.0);
        let global = self.module.add_global(ty, None, &name);
        global.set_constant(true);
        global.set_linkage(Linkage::Private);
        global.set_unnamed_address(UnnamedAddress::Global);
        // Its interface tables name the descriptor in turn.
        self.class_descriptors.set(id.0, global);
        global.set_initializer(&self.class_descriptor_value(class, ty)?);
        Ok(global.as_pointer_value())
    }

    fn class_descriptor_value(
        &self,
        class: &mir::Class,
        descriptor_type: StructType<'ctx>,
    ) -> Result<StructValue<'ctx>, BackendError> {
        let (context, module, program) = (self.context, self.module, self.program);
        let pointer = context.ptr_type(AddressSpace::default());
        let word = context.ptr_sized_int_type(self.target_data, None);
        let vtable = if class.virtual_methods.is_empty() {
            pointer.const_null()
        } else {
            let entries = class
                .virtual_methods
                .iter()
                .map(|entry| match entry.implementation {
                    Some(function) => self.function_address(function),
                    None => Ok(pointer.const_null()),
                })
                .collect::<Result<Vec<_>, _>>()?;
            let initializer = pointer.const_array(&entries);
            let global = module.add_global(
                initializer.get_type(),
                None,
                &format!("__doria_class_vtable_{}", class.id.0),
            );
            global.set_initializer(&initializer);
            global.set_constant(true);
            global.set_linkage(Linkage::Private);
            global.set_unnamed_address(UnnamedAddress::Global);
            global.as_pointer_value()
        };

        let mut ancestry = vec![0_u8; program.classes.len().div_ceil(8).max(1)];
        for ancestor in std::iter::once(&class.id).chain(&class.ancestors) {
            ancestry[ancestor.0 / 8] |= 1_u8 << (ancestor.0 % 8);
        }
        let ancestry = context.const_string(&ancestry, false);
        let ancestry_global = module.add_global(
            ancestry.get_type(),
            None,
            &format!("__doria_class_ancestry_{}", class.id.0),
        );
        ancestry_global.set_initializer(&ancestry);
        ancestry_global.set_constant(true);
        ancestry_global.set_linkage(Linkage::Private);
        ancestry_global.set_unnamed_address(UnnamedAddress::Global);

        let parent = match class.parent {
            Some(parent) => self.class_descriptor(parent)?,
            None => pointer.const_null(),
        };
        let drop = self
            .class_drop(class.id)?
            .as_global_value()
            .as_pointer_value();
        let mut views = vec![pointer.const_null(); program.interface_types.len()];
        for table in program
            .interface_vtables
            .iter()
            .filter(|table| table.implementing_type == mir::ImplementingType::Class(class.id))
        {
            views[table.interface.0] = self.interface_vtable(table.id)?;
        }
        let views = pointer.const_array(&views);
        let views_global = module.add_global(
            views.get_type(),
            None,
            &format!("__doria_class_interfaces_{}", class.id.0),
        );
        views_global.set_initializer(&views);
        views_global.set_constant(true);
        views_global.set_linkage(Linkage::Private);
        let initializer = descriptor_type.const_named_struct(&[
            parent.into(),
            word.const_int(class.id.0 as u64, false).into(),
            drop.into(),
            vtable.into(),
            ancestry_global.as_pointer_value().into(),
            views_global.as_pointer_value().into(),
        ]);
        Ok(initializer)
    }

    pub(super) fn static_value(
        &self,
        id: mir::StaticId,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        if let Some(global) = self.statics.get(id.0) {
            return Ok(global.as_pointer_value());
        }
        let property = static_definition(self.program, id)?;
        let (context, module, program) = (self.context, self.module, self.program);
        let target_data = self.target_data;
        let usize_type = context.ptr_sized_int_type(target_data, None);
        let symbol = format!(
            "__doria_static_{}_{}_{}",
            property.class.0, property.id.0, property.name
        );
        let global = match &property.initializer {
            mir::StaticValue::Scalar(value) => {
                let initializer = scalar_constant(context, *value);
                // A nullable pointer's initializer is its word.
                let initializer = if matches!(property.ty, mir::Type::NullableScalar(scalar)
                    if !native_closure_abi::nullable_scalar_is_zero_is_null(scalar))
                {
                    let ty =
                        llvm_type(context, target_data, program, property.ty).into_struct_type();
                    ty.const_named_struct(&[usize_type.const_int(1, false).into(), initializer])
                        .into()
                } else {
                    initializer
                };
                let global = module.add_global(initializer.get_type(), None, &symbol);
                global.set_initializer(&initializer);
                global
            }
            mir::StaticValue::Null => {
                let ty = llvm_type(context, target_data, program, property.ty);
                let global = module.add_global(ty, None, &symbol);
                global.set_initializer(&ty.const_zero());
                // A value held in memory is read with its own alignment.
                if let Some(layout) = native_closure_abi::memory_value_layout(property.ty) {
                    global.set_alignment(layout.align);
                }
                global
            }
            mir::StaticValue::String(value) => {
                let bytes = context.const_string(value.as_bytes(), false);
                let object_type = context.struct_type(
                    &[
                        usize_type.into(),
                        usize_type.into(),
                        bytes.get_type().into(),
                    ],
                    false,
                );
                let object = object_type.const_named_struct(&[
                    usize_type.const_all_ones().into(),
                    usize_type.const_int(value.len() as u64, false).into(),
                    bytes.into(),
                ]);
                let object_global =
                    module.add_global(object_type, None, &format!("{symbol}_string"));
                object_global.set_initializer(&object);
                object_global.set_constant(true);
                object_global.set_linkage(Linkage::Private);
                object_global.set_unnamed_address(UnnamedAddress::Global);

                let initializer: BasicValueEnum<'ctx> =
                    if matches!(property.ty, mir::Type::NullableString) {
                        let ty = llvm_type(context, target_data, program, property.ty)
                            .into_struct_type();
                        ty.const_named_struct(&[
                            usize_type.const_int(1, false).into(),
                            object_global.as_pointer_value().into(),
                        ])
                        .into()
                    } else {
                        object_global.as_pointer_value().into()
                    };
                let global = module.add_global(initializer.get_type(), None, &symbol);
                global.set_initializer(&initializer);
                global
            }
            mir::StaticValue::PayloadEnum(value) => {
                let ty = llvm_type(context, target_data, program, property.ty);
                let global = module.add_global(ty, None, &symbol);
                global.set_initializer(&ty.const_zero());
                global.set_alignment(value.ty.align);
                global
            }
            // A foreign struct or union is plain bytes: its static data is
            // the constant's bytes (Decision 0148 section 6).
            mir::StaticValue::ForeignAggregate(value) => {
                let bytes = if matches!(property.ty, mir::Type::NullableForeignAggregate(_)) {
                    value.nullable_bytes()
                } else {
                    value.bytes()
                };
                let initializer = context.const_string(&bytes, false);
                let global = module.add_global(initializer.get_type(), None, &symbol);
                global.set_initializer(&initializer);
                global.set_alignment(value.ty.align);
                global
            }
        };
        global.set_constant(
            !property.writable && !matches!(property.initializer, mir::StaticValue::PayloadEnum(_)),
        );
        global.set_linkage(Linkage::Internal);
        self.statics.set(id.0, global);
        Ok(global.as_pointer_value())
    }

    pub(super) fn interface_vtable(
        &self,
        id: mir::InterfaceVtableId,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        if let Some(global) = self.interface_vtables.get(id.0) {
            return Ok(global.as_pointer_value());
        }
        let table = self
            .program
            .interface_vtables
            .get(id.0)
            .filter(|table| table.id == id)
            .ok_or_else(|| malformed_mir(format!("interface vtable{} does not exist", id.0)))?;
        let ty = interface_vtable_type(self.context, self.target_data, table.methods.len());
        let name = format!("__doria_interface_vtable_{}", id.0);
        let global = self.module.add_global(ty, None, &name);
        global.set_constant(true);
        global.set_linkage(Linkage::Internal);
        // The descriptor of its class names the table in turn.
        self.interface_vtables.set(id.0, global);
        global.set_initializer(&match table.implementing_type {
            mir::ImplementingType::Class(class) => self.class_vtable_value(table, class)?,
            mir::ImplementingType::Collection(collection) => {
                self.collection_vtable_value(table, collection, false)?
            }
            mir::ImplementingType::CollectionIterator(collection) => {
                self.collection_vtable_value(table, collection, true)?
            }
        });
        Ok(global.as_pointer_value())
    }

    fn collection_vtable_value(
        &self,
        table: &mir::InterfaceVtable,
        collection: mir::CollectionTypeId,
        cursor: bool,
    ) -> Result<StructValue<'ctx>, BackendError> {
        let (context, module, program) = (self.context, self.module, self.program);
        let target_data = self.target_data;
        let pointer = context.ptr_type(AddressSpace::default());
        let word = context.ptr_sized_int_type(target_data, None);
        let drop = if cursor {
            module
                .get_function(crate::native_abi::COLLECTION_ITERATOR_DROP)
                .unwrap_or_else(|| {
                    module.add_function(
                        crate::native_abi::COLLECTION_ITERATOR_DROP,
                        context
                            .void_type()
                            .fn_type(&[pointer.into(), pointer.into()], false),
                        None,
                    )
                })
        } else {
            self.collection_drop(collection)?
        }
        .as_global_value()
        .as_pointer_value();
        let prefix = format!("__doria_interface_vtable_{}", table.id.0);
        let name = format!(
            "{}collection#{}",
            if cursor { "iterator " } else { "" },
            collection.0
        );
        let type_name = define_bytes(
            context,
            module,
            name.as_bytes(),
            &format!("{prefix}_type_name"),
        );
        let ancestry = define_bytes(
            context,
            module,
            &vec![0; program.classes.len().div_ceil(8).max(1)],
            &format!("{prefix}_ancestry"),
        );
        let mut views = vec![pointer.const_null(); program.interface_types.len()];
        for view in program
            .interface_vtables
            .iter()
            .filter(|view| view.implementing_type == table.implementing_type)
        {
            views[view.interface.0] = self.interface_vtable(view.id)?;
        }
        let views = pointer.const_array(&views);
        let view_global = module.add_global(views.get_type(), None, &format!("{prefix}_views"));
        view_global.set_initializer(&views);
        view_global.set_constant(true);
        view_global.set_linkage(Linkage::Internal);
        let descriptor_type = class_descriptor_type(context, target_data);
        let descriptor = module.add_global(descriptor_type, None, &format!("{prefix}_type"));
        descriptor.set_initializer(
            &descriptor_type.const_named_struct(&[
                pointer.const_null().into(),
                word.const_int(
                    u64::MAX - (collection.0 as u64 * 2 + u64::from(cursor)),
                    false,
                )
                .into(),
                drop.into(),
                pointer.const_null().into(),
                ancestry.into(),
                view_global.as_pointer_value().into(),
            ]),
        );
        descriptor.set_constant(true);
        descriptor.set_linkage(Linkage::Internal);
        let methods = table
            .methods
            .iter()
            .map(|id| self.function_address(*id))
            .collect::<Result<Vec<_>, _>>()?;
        let initializer = interface_vtable_type(context, target_data, methods.len())
            .const_named_struct(&[
                type_name.into(),
                word.const_int(name.len() as u64, false).into(),
                word.const_zero().into(),
                drop.into(),
                word.const_zero().into(),
                word.const_zero().into(),
                word.const_zero().into(),
                word.const_zero().into(),
                descriptor.as_pointer_value().into(),
                word.const_int(table.interface.0 as u64, false).into(),
                word.const_zero().into(),
                word.const_zero().into(),
                pointer.const_array(&methods).into(),
            ]);
        Ok(initializer)
    }

    fn class_vtable_value(
        &self,
        table: &mir::InterfaceVtable,
        class_id: ClassId,
    ) -> Result<StructValue<'ctx>, BackendError> {
        let (context, module, program) = (self.context, self.module, self.program);
        let target_data = self.target_data;
        let pointer = context.ptr_type(AddressSpace::default());
        let word = context.ptr_sized_int_type(target_data, None);
        let class = class_definition(program, class_id)?;
        let descriptor = table
            .error_descriptor
            .map(|id| &program.error_descriptors[id.0]);
        let message_offset = descriptor
            .map(|descriptor| {
                class
                    .layout
                    .properties
                    .iter()
                    .find(|property| property.id == descriptor.message_property)
                    .map(|property| property.offset)
                    .ok_or_else(|| malformed_mir("Error message property has no class layout"))
            })
            .transpose()?
            .unwrap_or(0);
        let io_transferred_count_offset = descriptor
            .and_then(|descriptor| descriptor.io_transferred_byte_count_property)
            .map(|property| {
                class
                    .layout
                    .properties
                    .iter()
                    .find(|layout| layout.id == property)
                    .map(|layout| layout.offset)
                    .ok_or_else(|| malformed_mir("IoError progress property has no class layout"))
            })
            .transpose()?;
        let drop = self
            .class_drop(class_id)?
            .as_global_value()
            .as_pointer_value();
        let type_name = define_bytes(
            context,
            module,
            class.name.as_bytes(),
            &format!("__doria_interface_vtable_{}_type_name", table.id.0),
        );
        let assertion_offsets = descriptor
            .and_then(|descriptor| descriptor.assertion.as_ref())
            .map(|assertion| {
                let values = assertion
                    .fact_properties
                    .iter()
                    .map(|property| {
                        class
                            .layout
                            .properties
                            .iter()
                            .find(|layout| layout.id == *property)
                            .map(|layout| word.const_int(u64::from(layout.offset), false))
                            .ok_or_else(|| {
                                malformed_mir("AssertionError fact property has no class layout")
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let array = word.const_array(&values);
                let global = module.add_global(
                    array.get_type(),
                    None,
                    &format!("__doria_interface_vtable_{}_assertion_offsets", table.id.0),
                );
                global.set_initializer(&array);
                global.set_constant(true);
                global.set_linkage(Linkage::Internal);
                Ok::<_, BackendError>(global.as_pointer_value().const_to_int(word))
            })
            .transpose()?
            .unwrap_or_else(|| word.const_zero());
        let methods = table
            .methods
            .iter()
            .map(|function| self.function_address(*function))
            .collect::<Result<Vec<_>, _>>()?;
        let initializer = interface_vtable_type(context, target_data, table.methods.len())
            .const_named_struct(&[
                type_name.into(),
                word.const_int(class.name.len() as u64, false).into(),
                word.const_int(u64::from(message_offset), false).into(),
                drop.into(),
                word.const_int(u64::from(class.layout.size), false).into(),
                word.const_int(u64::from(class.error_origin_offset.unwrap_or(0)), false)
                    .into(),
                assertion_offsets.into(),
                word.const_int(
                    descriptor
                        .and_then(|descriptor| descriptor.assertion.as_ref())
                        .map_or(0, |_| crate::native_abi::ASSERTION_ERROR_DESCRIPTOR_MAGIC),
                    false,
                )
                .into(),
                self.class_descriptor(class_id)?.into(),
                word.const_int(table.interface.0 as u64, false).into(),
                word.const_int(u64::from(io_transferred_count_offset.unwrap_or(0)), false)
                    .into(),
                word.const_int(
                    io_transferred_count_offset
                        .map_or(0, |_| crate::native_abi::IO_ERROR_PROGRESS_DESCRIPTOR_MAGIC),
                    false,
                )
                .into(),
                pointer.const_array(&methods).into(),
            ]);
        Ok(initializer)
    }

    pub(super) fn error_origin(
        &self,
        id: mir::ErrorOriginId,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        if let Some(global) = self.error_origins.get(id.0) {
            return Ok(global.as_pointer_value());
        }
        let origin = self
            .program
            .error_origins
            .get(id.0)
            .filter(|origin| origin.id == id)
            .ok_or_else(|| malformed_mir(format!("Error origin{} does not exist", id.0)))?;
        let (context, module, program) = (self.context, self.module, self.program);
        let pointer = context.ptr_type(AddressSpace::default());
        let word = context.ptr_sized_int_type(self.target_data, None);
        let origin_type = context.struct_type(
            &[
                pointer.into(),
                word.into(),
                pointer.into(),
                word.into(),
                word.into(),
                word.into(),
                pointer.into(),
                word.into(),
            ],
            false,
        );
        let doria_source = program
            .source_for_span(origin.span)
            .unwrap_or(&program.source);
        let prefix = format!("__doria_error_origin_{}", origin.id.0);
        let symbols = SourceDataSymbols::new(doria_source);
        let path = define_bytes(context, module, doria_source.path.as_bytes(), &symbols.path);
        let source = define_bytes(context, module, doria_source.text.as_bytes(), &symbols.text);
        let callable = define_bytes(
            context,
            module,
            origin.callable.as_bytes(),
            &format!("{prefix}_callable"),
        );
        let initializer = origin_type.const_named_struct(&[
            path.into(),
            word.const_int(doria_source.path.len() as u64, false).into(),
            source.into(),
            word.const_int(doria_source.text.len() as u64, false).into(),
            word.const_int(origin.span.start as u64, false).into(),
            word.const_int(origin.span.end as u64, false).into(),
            callable.into(),
            word.const_int(origin.callable.len() as u64, false).into(),
        ]);
        let global = module.add_global(origin_type, None, &prefix);
        global.set_initializer(&initializer);
        global.set_constant(true);
        global.set_linkage(Linkage::Internal);
        self.error_origins.set(id.0, global);
        Ok(global.as_pointer_value())
    }
}

fn interface_vtable_type<'ctx>(
    context: &'ctx Context,
    target_data: &TargetData,
    methods: usize,
) -> StructType<'ctx> {
    let mut fields = interface_vtable_header_type(context, target_data).get_field_types();
    fields.push(
        context
            .ptr_type(AddressSpace::default())
            .array_type(methods as u32)
            .into(),
    );
    context.struct_type(&fields, false)
}
