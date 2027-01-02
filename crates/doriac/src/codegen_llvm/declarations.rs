//! What a module declares: the functions, tables and records its code names.
//!
//! An item is declared, and described when its contents are part of the
//! module, the first time code or another item names it. A module therefore
//! holds what it uses, however large the program is.

use std::cell::RefCell;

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
use crate::native_types::{InterfaceViews, NativeTypes, NO_ANCESTRY};
use crate::source::{SourceFile, SourceId};

/// A function that a module can define. Every other function a module names
/// belongs to the runtime or to foreign code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Item {
    Function(mir::FunctionId),
    /// Destroys an object and frees its storage.
    ClassDrop(ClassId),
    /// Destroys an object that a shared control block stores.
    ClassContentsDrop(ClassId),
    CollectionDrop(mir::CollectionTypeId),
    ClosureDrop(mir::ClosureDescriptorId),
    /// Appends to a collection of one form of element.
    Append(collection_access::AppendForm),
    /// An operation of a shared control block, by the symbol the runtime
    /// gives its own version.
    SharedOperation(&'static str),
    /// Fills in the control block before an object constructed for it.
    SharedInitialize(shared_control::Family),
    /// Builds the Error a failed I/O operation reported.
    IoError,
    /// What C calls to enter a function.
    CEntry(mir::FunctionId),
    StreamCallback(mir::Type, crate::compiler_known_stream::StreamOperation),
    /// The process entry point.
    ProcessMain,
}

/// Data of the program that code names. Data that only describes one of
/// these, such as the methods of a class descriptor, belongs to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Data {
    ClosureDescriptor(mir::ClosureDescriptorId),
    ClassDescriptor(ClassId),
    InterfaceVtable(mir::InterfaceVtableId),
    Static(mir::StaticId),
    ErrorOrigin(mir::ErrorOriginId),
    /// `DrCallableV1`: the static record every frame of a function refers to.
    Callable(mir::FunctionId),
    SourcePath(SourceId),
    SourceText(SourceId),
}

impl Data {
    /// Whether this says where code comes from. No code reads it, so a module
    /// can leave out what it says.
    pub(super) fn describes_source(self) -> bool {
        matches!(
            self,
            Self::ErrorOrigin(_) | Self::Callable(_) | Self::SourcePath(_) | Self::SourceText(_)
        )
    }
}

/// What every module of one program is built from.
#[derive(Clone, Copy)]
pub(super) struct Source<'a> {
    pub(super) program: &'a mir::Program,
    pub(super) facts: &'a mir_validation::OptimizationFacts,
    pub(super) types: &'a NativeTypes,
    pub(super) companion: Option<&'a mir::companion::CompanionLibrary>,
}

pub(super) struct Declarations<'a, 'ctx> {
    context: &'ctx Context,
    module: &'a Module<'ctx>,
    target_data: &'a TargetData,
    program: &'a mir::Program,
    source: Source<'a>,
    export: crate::native_abi::SymbolExport,
    pub(super) types: &'a NativeTypes,
    /// Whether the module holds what [`Data::describes_source`].
    describes_source: bool,
    items: RefCell<Named<Item, FunctionValue<'ctx>>>,
    data: RefCell<Named<Data, GlobalValue<'ctx>>>,
    /// The bodies nested in a function, which only that function names.
    nested: RefCell<Vec<(mir::FunctionId, FunctionValue<'ctx>)>>,
    /// The sites that the active words of a function with nested bodies list.
    active_sites: RefCell<HashMap<mir::FunctionId, Vec<u64>>>,
}

/// What something names, in the order it was first named.
struct Named<K, V> {
    order: Vec<(K, V)>,
    places: HashMap<K, usize>,
}

impl<K: Copy + Eq + std::hash::Hash, V: Copy> Named<K, V> {
    fn new() -> Self {
        Self {
            order: Vec::new(),
            places: HashMap::default(),
        }
    }

    fn get(&self, key: K) -> Option<V> {
        self.places.get(&key).map(|place| self.order[*place].1)
    }

    fn insert(&mut self, key: K, value: V) {
        self.places.insert(key, self.order.len());
        self.order.push((key, value));
    }
}

impl<'a, 'ctx> Declarations<'a, 'ctx> {
    pub(super) fn new(
        context: &'ctx Context,
        module: &'a Module<'ctx>,
        target_data: &'a TargetData,
        source: Source<'a>,
        describes_source: bool,
    ) -> Self {
        let triple = module.get_triple();
        Self {
            context,
            module,
            target_data,
            program: source.program,
            source,
            export: crate::native_abi::SymbolExport::for_object(&triple.as_str().to_string_lossy()),
            types: source.types,
            describes_source,
            items: RefCell::new(Named::new()),
            data: RefCell::new(Named::new()),
            nested: RefCell::default(),
            active_sites: RefCell::default(),
        }
    }

    pub(super) fn program(&self) -> &'a mir::Program {
        self.program
    }

    /// Every item named so far, in that order.
    pub(super) fn items(&self) -> Vec<(Item, FunctionValue<'ctx>)> {
        self.items.borrow().order.clone()
    }

    /// All data named so far, in that order.
    pub(super) fn data(&self) -> Vec<(Data, GlobalValue<'ctx>)> {
        self.data.borrow().order.clone()
    }

    pub(super) fn nested(&self) -> Vec<(mir::FunctionId, FunctionValue<'ctx>)> {
        self.nested.borrow().clone()
    }

    pub(super) fn add_nested(&self, function: mir::FunctionId, body: FunctionValue<'ctx>) {
        self.nested.borrow_mut().push((function, body));
    }

    pub(super) fn active_sites(&self) -> HashMap<mir::FunctionId, Vec<u64>> {
        self.active_sites.borrow().clone()
    }

    /// Records the sites that the callable record of `function` lists.
    pub(super) fn set_active_sites(&self, function: &mir::Function, sites: Vec<u64>) {
        self.active_sites.borrow_mut().insert(function.id, sites);
        let record = self.data.borrow().get(Data::Callable(function.id));
        if let Some(record) = record.filter(|_| self.describes_source) {
            self.describe_callable(function, record);
        }
    }

    /// Names `data`, which describes it where this module holds it.
    pub(super) fn name_data(&self, data: Data) -> Result<(), BackendError> {
        match data {
            Data::ClosureDescriptor(id) => self.closure_descriptor(id)?,
            Data::ClassDescriptor(id) => self.class_descriptor(id)?,
            Data::InterfaceVtable(id) => self.interface_vtable(id)?,
            Data::Static(id) => self.static_value(id)?,
            Data::ErrorOrigin(id) => self.error_origin(id)?,
            Data::Callable(id) => self.callable_record(function_in(self.program, id)?),
            Data::SourcePath(id) | Data::SourceText(id) => {
                let source = (self.program.source_by_id(id)).unwrap_or(&self.program.source);
                self.source_file(source).0
            }
        };
        Ok(())
    }

    /// The function that `item` stands for.
    pub(super) fn item(&self, item: Item) -> Result<FunctionValue<'ctx>, BackendError> {
        if let Some(function) = self.items.borrow().get(item) {
            return Ok(function);
        }
        let function = self.declare(item)?;
        self.items.borrow_mut().insert(item, function);
        Ok(function)
    }

    fn declare(&self, item: Item) -> Result<FunctionValue<'ctx>, BackendError> {
        let (context, module, program) = (self.context, self.module, self.program);
        let pointer = context.ptr_type(AddressSpace::default());
        let drop = |name: String| {
            let ty = (context.void_type()).fn_type(&[pointer.into(), pointer.into()], false);
            Ok(module.add_function(&name, ty, Some(Linkage::Internal)))
        };
        match item {
            Item::Function(id) => {
                let function = function_in(program, id)?;
                let ty = function_type(context, self.target_data, program, function)?;
                let symbol = function_symbol(function);
                let value = module.add_function(&symbol, ty, Some(Linkage::Internal));
                apply_function_abi_attributes(context, value, function)?;
                self.apply_facts(value, function);
                Ok(value)
            }
            Item::ClassDrop(class) => {
                class_definition(program, class)?;
                drop(format!("__doria_drop_class_{}", self.types.class(class)))
            }
            Item::ClassContentsDrop(class) => {
                class_definition(program, class)?;
                drop(format!(
                    "__doria_drop_contents_class_{}",
                    self.types.class(class)
                ))
            }
            Item::CollectionDrop(collection) => {
                (program.collection_types)
                    .get(collection.0)
                    .filter(|definition| definition.id == collection)
                    .ok_or_else(|| malformed_mir("collection drop glue does not exist"))?;
                drop(format!(
                    "__doria_drop_collection_{}",
                    self.types.collection(collection)
                ))
            }
            Item::ClosureDrop(closure) => {
                closure_descriptor_in(program, closure)?;
                drop(format!(
                    "__doria_drop_closure_environment_{}",
                    self.types.closure(closure)
                ))
            }
            Item::Append(form) => Ok(form.declare(context, module)),
            Item::SharedOperation(symbol) => {
                shared_control::declare_operation(context, module, symbol)
            }
            Item::SharedInitialize(family) => {
                Ok(shared_control::declare_initialize(context, module, family))
            }
            Item::IoError => Ok(io_errors::declare(context, module)),
            Item::CEntry(id) => {
                let library = self.source.companion;
                c_entry::declare(context, module, program, library, self.export, id)
            }
            Item::StreamCallback(receiver, operation) => stream_callbacks::declare(
                context,
                module,
                self.target_data,
                self.types,
                receiver,
                operation,
            ),
            Item::ProcessMain => Ok(declare_process_main(context, module)),
        }
    }

    /// Gives `item` its body.
    pub(super) fn define(&self, item: Item) -> Result<(), BackendError> {
        let function = self.item(item)?;
        match item {
            Item::Function(id) => self.define_function(id),
            Item::ClassDrop(class) => self.define_class_drop(function, class, true),
            Item::ClassContentsDrop(class) => self.define_class_drop(function, class, false),
            Item::CollectionDrop(collection) => self.define_collection_drop(function, collection),
            Item::ClosureDrop(closure) => self.define_closure_drop(function, closure),
            Item::Append(form) => {
                let lowerer = self.lowerer(function, self.program.entry)?;
                lowerer.define_append(function, form)
            }
            Item::SharedOperation(symbol) => {
                let lowerer = self.lowerer(function, self.program.entry)?;
                lowerer.define_shared_operation(function, symbol)
            }
            Item::SharedInitialize(family) => {
                let lowerer = self.lowerer(function, self.program.entry)?;
                lowerer.define_shared_initialize(function, family)
            }
            Item::IoError => {
                let lowerer = self.lowerer(function, self.program.entry)?;
                lowerer.define_io_error(function)
            }
            Item::CEntry(id) => c_entry::define(self.context, self.module, self, id, function),
            Item::StreamCallback(receiver, operation) => {
                let plan = (self.program.stream_callback(receiver, operation))
                    .ok_or_else(|| malformed_mir("stream callback has no plan"))?;
                stream_callbacks::define(self.context, self.target_data, plan, function, self)
            }
            Item::ProcessMain => define_process_main(
                self.context,
                self.module,
                self.target_data,
                self.program,
                self,
                function,
            ),
        }
    }

    /// Defines everything that is named and has no body. What a body names is
    /// defined as well. `allow` can refuse an item.
    pub(super) fn define_named(
        &self,
        allow: impl Fn(Item) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        let mut next = 0;
        loop {
            let Some((item, function)) = self.items.borrow().order.get(next).copied() else {
                return Ok(());
            };
            if function.count_basic_blocks() == 0 {
                allow(item)?;
                self.define(item)?;
            }
            next += 1;
        }
    }

    fn define_function(&self, id: mir::FunctionId) -> Result<(), BackendError> {
        let (context, module, program) = (self.context, self.module, self.program);
        let function = function_in(program, id)?;
        let facts = &self.source.facts.functions[id.0];
        // A companion's functions keep the frames their host reads.
        let depth = match self.source.companion {
            Some(_) => 0,
            None => nested_calls::depth(program, function, facts.recursion),
        };
        let target_data = self.target_data;
        match depth {
            0 => define_function(context, module, target_data, program, function, self, facts),
            depth => nested_calls::define(
                context,
                module,
                target_data,
                program,
                function,
                self,
                facts,
                depth,
            ),
        }
    }

    pub(super) fn function(
        &self,
        id: mir::FunctionId,
    ) -> Result<FunctionValue<'ctx>, BackendError> {
        self.item(Item::Function(id))
    }

    fn address(&self, item: Item) -> Result<PointerValue<'ctx>, BackendError> {
        Ok(self.item(item)?.as_global_value().as_pointer_value())
    }

    fn function_address(&self, id: mir::FunctionId) -> Result<PointerValue<'ctx>, BackendError> {
        self.address(Item::Function(id))
    }

    /// Tells LLVM what MIR has proved about the parameters of `function`.
    fn apply_facts(&self, value: FunctionValue<'ctx>, function: &mir::Function) {
        let offset = native_closure_abi::NativeCallableSignaturePlan::direct(function)
            .source_parameter_offset() as u32;
        let parameters = &self.source.facts.functions[function.id.0].parameters;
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

    /// Lowers the body of an item that no function of the program declares,
    /// starting in its entry block. `function` supplies what the lowering of
    /// any body asks of its function.
    fn lowerer(
        &self,
        item: FunctionValue<'ctx>,
        function: mir::FunctionId,
    ) -> Result<FunctionLowerer<'ctx, '_>, BackendError> {
        let builder = self.context.create_builder();
        let entry = self.context.append_basic_block(item, "entry");
        builder.position_at_end(entry);
        // The first parameter of an item that can panic or run code of the
        // program is its caller's frame.
        let current_frame = item
            .get_first_param()
            .and_then(|parameter| PointerValue::try_from(parameter).ok())
            .ok_or_else(|| malformed_mir("a generated function has no pointer parameter"))?;
        Ok(FunctionLowerer {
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
            current_frame,
            return_address: None,
            checked_error_address: None,
            result_borrow_home_address: None,
            next_data_id: 0,
            defer_class_temporary_drops: false,
            deferred_class_temporary_drops: Vec::new(),
            io_report: Default::default(),
        })
    }

    /// Lowers the body of a drop function, and gives the value it destroys.
    fn drop_lowerer(
        &self,
        drop: FunctionValue<'ctx>,
        function: mir::FunctionId,
    ) -> Result<(FunctionLowerer<'ctx, '_>, PointerValue<'ctx>), BackendError> {
        let value = drop
            .get_nth_param(1)
            .ok_or_else(|| malformed_mir("a drop function is missing its value"))?;
        Ok((self.lowerer(drop, function)?, value.into_pointer_value()))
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
        drop: FunctionValue<'ctx>,
        collection: mir::CollectionTypeId,
    ) -> Result<(), BackendError> {
        let (mut lowerer, value) = self.drop_lowerer(drop, self.program.entry)?;
        lowerer.drop_collection_value(value, collection)?;
        build(lowerer.builder.build_return(None))?;
        Ok(())
    }

    fn define_closure_drop(
        &self,
        llvm_function: FunctionValue<'ctx>,
        closure: mir::ClosureDescriptorId,
    ) -> Result<(), BackendError> {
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
        if let Some(global) = self.data.borrow().get(Data::ClosureDescriptor(id)) {
            return Ok(global.as_pointer_value());
        }
        let descriptor = closure_descriptor_in(self.program, id)?;
        let entry = self.function_address(descriptor.entry_function)?;
        let drop = self.address(Item::ClosureDrop(id))?;
        let ty = closure_descriptor_type(self.context);
        let name = format!("__doria_closure_descriptor_{}", id.0);
        let global = self.module.add_global(ty, None, &name);
        global.set_initializer(&ty.const_named_struct(&[entry.into(), drop.into()]));
        global.set_constant(true);
        global.set_linkage(Linkage::Internal);
        self.data
            .borrow_mut()
            .insert(Data::ClosureDescriptor(id), global);
        Ok(global.as_pointer_value())
    }

    pub(super) fn class_descriptor(&self, id: ClassId) -> Result<PointerValue<'ctx>, BackendError> {
        if let Some(global) = self.data.borrow().get(Data::ClassDescriptor(id)) {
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
        self.data
            .borrow_mut()
            .insert(Data::ClassDescriptor(id), global);
        global.set_initializer(&self.class_descriptor_value(class, ty)?);
        Ok(global.as_pointer_value())
    }

    fn ancestry(&self, words: &[u32], name: &str) -> PointerValue<'ctx> {
        let word = self.context.i32_type();
        let words = (words.iter())
            .map(|value| word.const_int((*value).into(), false))
            .collect::<Vec<_>>();
        let words = word.const_array(&words);
        let global = self.module.add_global(words.get_type(), None, name);
        global.set_initializer(&words);
        global.set_constant(true);
        global.set_linkage(Linkage::Private);
        global.set_unnamed_address(UnnamedAddress::Global);
        global.as_pointer_value()
    }

    /// The views of a concrete type as interfaces, as [`InterfaceViews`] says.
    fn interface_views(
        &self,
        ty: mir::ImplementingType,
    ) -> Result<StructValue<'ctx>, BackendError> {
        let pointer = self.context.ptr_type(AddressSpace::default());
        let half = self.context.i32_type();
        let InterfaceViews {
            shift,
            mask,
            places,
        } = self.types.interface_views(ty);
        let views = (places.into_iter())
            .map(|view| match view {
                Some(view) => self.interface_vtable(view),
                None => Ok(pointer.const_null()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(self.context.const_struct(
            &[
                half.const_int(shift.into(), false).into(),
                half.const_int(mask.into(), false).into(),
                pointer.const_array(&views).into(),
            ],
            false,
        ))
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

        let ancestry = self.ancestry(
            &self.types.ancestry(program, class.id),
            &format!("__doria_class_ancestry_{}", class.id.0),
        );

        let parent = match class.parent {
            Some(parent) => self.class_descriptor(parent)?,
            None => pointer.const_null(),
        };
        let drop = self.address(Item::ClassDrop(class.id))?;
        let views = self.interface_views(mir::ImplementingType::Class(class.id))?;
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
            word.const_int(u64::from(self.types.class(class.id)), false)
                .into(),
            drop.into(),
            vtable.into(),
            ancestry.into(),
            views_global.as_pointer_value().into(),
        ]);
        Ok(initializer)
    }

    pub(super) fn static_value(
        &self,
        id: mir::StaticId,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        if let Some(global) = self.data.borrow().get(Data::Static(id)) {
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
        self.data.borrow_mut().insert(Data::Static(id), global);
        Ok(global.as_pointer_value())
    }

    pub(super) fn interface_vtable(
        &self,
        id: mir::InterfaceVtableId,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        if let Some(global) = self.data.borrow().get(Data::InterfaceVtable(id)) {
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
        self.data
            .borrow_mut()
            .insert(Data::InterfaceVtable(id), global);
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
        let (context, module) = (self.context, self.module);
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
            self.item(Item::CollectionDrop(collection))?
        }
        .as_global_value()
        .as_pointer_value();
        let prefix = format!("__doria_interface_vtable_{}", table.id.0);
        let name = format!(
            "{}collection#{}",
            if cursor { "iterator " } else { "" },
            self.types.collection(collection)
        );
        let type_name = define_bytes(
            context,
            module,
            name.as_bytes(),
            &format!("{prefix}_type_name"),
        );
        let ancestry = self.ancestry(&NO_ANCESTRY, &format!("{prefix}_ancestry"));
        let views = self.interface_views(table.implementing_type)?;
        let view_global = module.add_global(views.get_type(), None, &format!("{prefix}_views"));
        view_global.set_initializer(&views);
        view_global.set_constant(true);
        view_global.set_linkage(Linkage::Internal);
        let descriptor_type = class_descriptor_type(context, target_data);
        let descriptor = module.add_global(descriptor_type, None, &format!("{prefix}_type"));
        descriptor.set_initializer(
            &descriptor_type.const_named_struct(&[
                pointer.const_null().into(),
                word.const_int(self.types.collection_descriptor(collection, cursor), false)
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
                word.const_int(u64::from(self.types.interface(table.interface)), false)
                    .into(),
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
        let drop = self.address(Item::ClassDrop(class_id))?;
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
                word.const_int(u64::from(self.types.interface(table.interface)), false)
                    .into(),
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

    /// Declares data whose contents this module leaves out.
    fn declare_description(&self, data: Data, name: &str) -> PointerValue<'ctx> {
        let global = (self.module).add_global(self.context.i8_type(), None, name);
        global.set_constant(true);
        self.data.borrow_mut().insert(data, global);
        global.as_pointer_value()
    }

    /// The path and the text of `source`. Every frame, error origin and the
    /// process entry refer to the same data.
    pub(super) fn source_file(
        &self,
        source: &SourceFile,
    ) -> (PointerValue<'ctx>, PointerValue<'ctx>) {
        let named = |data, name: String, bytes: &str| {
            if let Some(global) = self.data.borrow().get(data) {
                return global.as_pointer_value();
            }
            if !self.describes_source {
                return self.declare_description(data, &name);
            }
            define_bytes(self.context, self.module, bytes.as_bytes(), &name);
            let global = (self.module.get_global(&name)).expect("the bytes were just defined");
            self.data.borrow_mut().insert(data, global);
            global.as_pointer_value()
        };
        let id = source.id;
        let path = format!("__doria_source_path_{}", id.0);
        let text = format!("__doria_source_text_{}", id.0);
        (
            named(Data::SourcePath(id), path, &source.path),
            named(Data::SourceText(id), text, &source.text),
        )
    }

    /// The record every frame of `function` refers to.
    pub(super) fn callable_record(&self, function: &mir::Function) -> PointerValue<'ctx> {
        let data = Data::Callable(function.id);
        if let Some(global) = self.data.borrow().get(data) {
            return global.as_pointer_value();
        }
        let name = format!("__doria_callable_{}", function.id.0);
        if !self.describes_source {
            return self.declare_description(data, &name);
        }
        let ty = callable_type(self.context, self.target_data);
        let global = self.module.add_global(ty, None, &name);
        global.set_constant(true);
        global.set_linkage(Linkage::Private);
        self.data.borrow_mut().insert(data, global);
        self.describe_callable(function, global);
        global.as_pointer_value()
    }

    /// Fills in the record of `function` with what is known of its sites.
    fn describe_callable(&self, function: &mir::Function, record: GlobalValue<'ctx>) {
        let sites = match self.active_sites.borrow().get(&function.id) {
            Some(spans) => {
                let word = self.context.i64_type();
                let spans = spans.iter().map(|span| word.const_int(*span, false));
                let table = word.const_array(&spans.collect::<Vec<_>>());
                let name = format!("__doria_active_sites_{}", function.id.0);
                let global = self.module.add_global(table.get_type(), None, &name);
                global.set_initializer(&table);
                global.set_constant(true);
                global.set_linkage(Linkage::Private);
                global.as_pointer_value()
            }
            // An active word is a span unless the record lists sites.
            None => (self.context.ptr_type(AddressSpace::default())).const_null(),
        };
        let source =
            (self.program.source_for_span(function.source_span)).unwrap_or(&self.program.source);
        let (path, text) = self.source_file(source);
        let name = self.program.diagnostic_callable_name(function);
        let symbol = format!("__doria_function_name_{}", function.id.0);
        let name_data = define_bytes(self.context, self.module, name.as_bytes(), &symbol);
        let ty = callable_type(self.context, self.target_data);
        let word = |value: usize| {
            let ty = self.context.ptr_sized_int_type(self.target_data, None);
            ty.const_int(value as u64, false).into()
        };
        let value = ty.const_named_struct(&[
            name_data.into(),
            word(name.len()),
            path.into(),
            word(source.path.len()),
            text.into(),
            word(source.text.len()),
            word(function.source_span.start),
            sites.into(),
        ]);
        record.set_initializer(&value);
    }

    pub(super) fn error_origin(
        &self,
        id: mir::ErrorOriginId,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        if let Some(global) = self.data.borrow().get(Data::ErrorOrigin(id)) {
            return Ok(global.as_pointer_value());
        }
        let origin = self
            .program
            .error_origins
            .get(id.0)
            .filter(|origin| origin.id == id)
            .ok_or_else(|| malformed_mir(format!("Error origin{} does not exist", id.0)))?;
        let prefix = format!("__doria_error_origin_{}", id.0);
        if !self.describes_source {
            return Ok(self.declare_description(Data::ErrorOrigin(id), &prefix));
        }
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
        let (path, source) = self.source_file(doria_source);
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
        self.data.borrow_mut().insert(Data::ErrorOrigin(id), global);
        Ok(global.as_pointer_value())
    }
}

/// `DrCallableV1`: a name, the path and the text of a source file, each with
/// its length, where the function starts, and its active sites.
fn callable_type<'ctx>(context: &'ctx Context, target_data: &TargetData) -> StructType<'ctx> {
    let pointer = context.ptr_type(AddressSpace::default()).into();
    let word = context.ptr_sized_int_type(target_data, None).into();
    let fields = [pointer, word, pointer, word, pointer, word, word, pointer];
    context.struct_type(&fields, false)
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
