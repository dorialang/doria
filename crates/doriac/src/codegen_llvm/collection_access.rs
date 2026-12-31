//! The common path of a collection operation, written into the program.
//!
//! The runtime owns every collection operation. Its functions serve all
//! element types, so each call works out the collection's kind and element
//! width again from the header. Both are known here, which leaves a few
//! loads and one test of the length. A path that has to grow the storage,
//! build or change a membership index, or report a panic still calls the
//! runtime, and so does every collection whose elements are held by address.
//!
//! [`collection_header_type`] is the one description of the header, and a
//! test holds it to the runtime's own.

use super::declarations::Item;
use super::*;
use crate::native_abi::{
    COLLECTION_CAPACITY_FIELD, COLLECTION_HEAD_FIELD, COLLECTION_INDEX_KEYED_FIELD,
    COLLECTION_INDEX_KIND_FIELD, COLLECTION_INDEX_SLOTS_FIELD, COLLECTION_KEYS_FIELD,
    COLLECTION_STRING_POSITION, COLLECTION_VALUE_NULLABLE_FIELD,
};

/// How one collection stores an element that travels as a word.
#[derive(Clone, Copy)]
pub(super) struct WordElements {
    kind: mir::CollectionKind,
    /// Bytes per element. Sixteen is a presence word followed by the value.
    width: u8,
    nullable: bool,
    region: MemoryRegion,
}

/// The elements that one append function serves: every type of this form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct AppendForm {
    deque: bool,
    width: u8,
    nullable: bool,
    front: bool,
}

impl AppendForm {
    pub(super) fn declare<'ctx>(
        self,
        context: &'ctx Context,
        module: &Module<'ctx>,
    ) -> FunctionValue<'ctx> {
        let name = format!(
            "__doria_{}_append_{}{}{}",
            if self.deque { "deque" } else { "list" },
            self.width,
            if self.nullable { "_nullable" } else { "" },
            if self.front { "_front" } else { "" },
        );
        let pointer = context.ptr_type(AddressSpace::default());
        let mut parameters = vec![pointer.into(), context.i64_type().into()];
        if self.nullable {
            parameters.push(context.i8_type().into());
        }
        let ty = context.void_type().fn_type(&parameters, false);
        let append = module.add_function(&name, ty, Some(Linkage::Internal));
        let noinline = inkwell::attributes::Attribute::get_named_enum_kind_id("noinline");
        append.add_attribute(
            AttributeLoc::Function,
            context.create_enum_attribute(noinline, 0),
        );
        append
    }
}

/// Which element of a collection an access names.
#[derive(Clone, Copy)]
enum Place<'ctx> {
    First,
    Last,
    At(IntValue<'ctx>),
}

/// A direct path and the runtime call that covers every other case.
struct Paths<'ctx> {
    runtime: BasicBlock<'ctx>,
    done: BasicBlock<'ctx>,
}

impl<'ctx> FunctionLowerer<'ctx, '_> {
    /// `None` when elements are held by address or the kind orders them.
    pub(super) fn word_elements(&self, definition: &mir::CollectionType) -> Option<WordElements> {
        if type_uses_aggregate_collection_storage(self.program, definition.value)
            || !matches!(
                definition.kind,
                mir::CollectionKind::List
                    | mir::CollectionKind::TypedArray
                    | mir::CollectionKind::Deque
                    | mir::CollectionKind::Set
                    | mir::CollectionKind::Dictionary
            )
        {
            return None;
        }
        let pointer_width = self.target_data.get_pointer_byte_size(None) as u8;
        let width = collection_value_width(definition.value, pointer_width)?;
        let nullable = nullable_payload_type(definition.value).is_some();
        (matches!(width, 1 | 2 | 4 | 8) || (width == 16 && nullable)).then_some(WordElements {
            kind: definition.kind,
            width,
            nullable,
            region: MemoryRegion::elements(definition.value),
        })
    }

    fn collection_field_address(
        &self,
        collection: PointerValue<'ctx>,
        field: u32,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        build(self.builder.build_struct_gep(
            collection_header_type(self.context, self.target_data),
            collection,
            field,
            "collection.field",
        ))
    }

    fn collection_word_field(
        &self,
        collection: PointerValue<'ctx>,
        field: u32,
        name: &str,
    ) -> Result<IntValue<'ctx>, BackendError> {
        let address = self.collection_field_address(collection, field)?;
        Ok(self
            .load_collection_memory(
                self.context.ptr_sized_int_type(self.target_data, None),
                address,
                name,
                MemoryRegion::CollectionHeader,
            )?
            .into_int_value())
    }

    /// How many elements a live collection of any kind but `Bytes` holds.
    pub(super) fn collection_length(
        &self,
        collection: PointerValue<'ctx>,
    ) -> Result<IntValue<'ctx>, BackendError> {
        self.collection_word_field(collection, COLLECTION_LENGTH_FIELD, "collection.length")
    }

    /// The word of the element at a position known to be below the length.
    pub(super) fn stored_word(
        &self,
        collection: PointerValue<'ctx>,
        elements: WordElements,
        position: IntValue<'ctx>,
    ) -> Result<IntValue<'ctx>, BackendError> {
        let address = self.word_element_address(collection, elements, position)?;
        Ok(self.load_word_element(elements, address)?.1)
    }

    fn collection_pointer_field(
        &self,
        collection: PointerValue<'ctx>,
        field: u32,
        name: &str,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        let address = self.collection_field_address(collection, field)?;
        Ok(self
            .load_collection_memory(
                self.context.ptr_type(AddressSpace::default()),
                address,
                name,
                MemoryRegion::CollectionHeader,
            )?
            .into_pointer_value())
    }

    fn store_collection_field(
        &self,
        collection: PointerValue<'ctx>,
        field: u32,
        value: IntValue<'ctx>,
    ) -> Result<(), BackendError> {
        let address = self.collection_field_address(collection, field)?;
        self.store_collection_memory(address, value.into(), MemoryRegion::CollectionHeader)
    }

    fn begin_collection_paths(&self) -> Result<Paths<'ctx>, BackendError> {
        let function = current_function(&self.builder)?;
        Ok(Paths {
            runtime: self
                .context
                .append_basic_block(function, "collection.runtime"),
            done: self.context.append_basic_block(function, "collection.done"),
        })
    }

    /// Continues on the direct path unless `leave` holds, which is rare.
    fn leave_for_runtime(
        &self,
        paths: &Paths<'ctx>,
        leave: IntValue<'ctx>,
    ) -> Result<(), BackendError> {
        let direct = self
            .context
            .append_basic_block(current_function(&self.builder)?, "collection.direct");
        let branch = build(
            self.builder
                .build_conditional_branch(leave, paths.runtime, direct),
        )?;
        let weight = |value| self.context.i32_type().const_int(value, false).into();
        let weights = self.context.metadata_node(&[
            self.context.metadata_string("branch_weights").into(),
            weight(1),
            weight(2000),
        ]);
        branch
            .set_metadata(weights, self.context.get_kind_id("prof"))
            .map_err(|error| {
                backend_failure(format!("failed to attach branch weights: {error}"))
            })?;
        self.builder.position_at_end(direct);
        Ok(())
    }

    /// Ends the current path and returns the block it ends in.
    fn finish_path(&self, done: BasicBlock<'ctx>) -> Result<BasicBlock<'ctx>, BackendError> {
        let end = self
            .builder
            .get_insert_block()
            .ok_or_else(|| malformed_mir("collection path has no block"))?;
        build(self.builder.build_unconditional_branch(done))?;
        Ok(end)
    }

    fn join_paths(
        &self,
        name: &str,
        paths: &[(BasicValueEnum<'ctx>, BasicBlock<'ctx>)],
    ) -> Result<BasicValueEnum<'ctx>, BackendError> {
        let phi = build(self.builder.build_phi(paths[0].0.get_type(), name))?;
        for (value, block) in paths {
            phi.add_incoming(&[(value, *block)]);
        }
        Ok(phi.as_basic_value())
    }

    /// Whether the runtime path has been entered. Otherwise the block goes.
    fn keep_runtime_path(&self, paths: &Paths<'ctx>) -> Result<bool, BackendError> {
        if paths.runtime.get_first_use().is_some() {
            return Ok(true);
        }
        // SAFETY: nothing refers to the block, and it is empty.
        unsafe { paths.runtime.delete() }
            .map_err(|()| backend_failure("failed to remove an unused collection path"))?;
        Ok(false)
    }

    /// Changing the elements of a collection that has a membership index
    /// changes the index too, which the runtime does. A deque has none.
    fn has_membership_index(
        &self,
        collection: PointerValue<'ctx>,
        elements: WordElements,
    ) -> Result<Option<IntValue<'ctx>>, BackendError> {
        if elements.kind == mir::CollectionKind::Deque {
            return Ok(None);
        }
        let index = self.collection_pointer_field(
            collection,
            COLLECTION_INDEX_FIELD,
            "collection.membership.index",
        )?;
        build(self.builder.build_is_not_null(index, "collection.indexed")).map(Some)
    }

    /// The storage slot after `offset` steps from a deque's first slot, where
    /// both are at most the capacity.
    fn wrapped_slot(
        &self,
        collection: PointerValue<'ctx>,
        head: IntValue<'ctx>,
        offset: IntValue<'ctx>,
    ) -> Result<IntValue<'ctx>, BackendError> {
        let capacity = self.collection_word_field(
            collection,
            COLLECTION_CAPACITY_FIELD,
            "collection.capacity",
        )?;
        let slot = build(self.builder.build_int_nuw_add(head, offset, "deque.slot"))?;
        let over = build(self.builder.build_int_compare(
            IntPredicate::UGE,
            slot,
            capacity,
            "deque.slot.wraps",
        ))?;
        let wrapped = build(
            self.builder
                .build_int_sub(slot, capacity, "deque.slot.wrapped"),
        )?;
        Ok(build(
            self.builder
                .build_select(over, wrapped, slot, "deque.slot.in-storage"),
        )?
        .into_int_value())
    }

    /// The address of the element `position` places from the first.
    fn word_element_address(
        &self,
        collection: PointerValue<'ctx>,
        elements: WordElements,
        position: IntValue<'ctx>,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        let slot = if elements.kind == mir::CollectionKind::Deque {
            let head =
                self.collection_word_field(collection, COLLECTION_HEAD_FIELD, "deque.head")?;
            self.wrapped_slot(collection, head, position)?
        } else {
            position
        };
        self.word_slot_address(collection, elements, slot)
    }

    fn word_slot_address(
        &self,
        collection: PointerValue<'ctx>,
        elements: WordElements,
        slot: IntValue<'ctx>,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        let values = self.collection_pointer_field(
            collection,
            COLLECTION_VALUES_FIELD,
            "collection.values",
        )?;
        let storage = self.context.i8_type().array_type(u32::from(elements.width));
        // SAFETY: the caller has proved that the slot is inside the storage.
        build(unsafe {
            self.builder
                .build_in_bounds_gep(storage, values, &[slot], "collection.value.address")
        })
    }

    fn word_slot_half(
        &self,
        address: PointerValue<'ctx>,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        // SAFETY: a sixteen-byte slot is a presence word and a value word.
        build(unsafe {
            self.builder.build_in_bounds_gep(
                self.context.i64_type(),
                address,
                &[self.context.i64_type().const_int(1, false)],
                "collection.value.word.address",
            )
        })
    }

    /// Reads a slot as the runtime does: whether it holds a value, and the
    /// value's word.
    fn load_word_element(
        &self,
        elements: WordElements,
        address: PointerValue<'ctx>,
    ) -> Result<(IntValue<'ctx>, IntValue<'ctx>), BackendError> {
        let word_type = self.context.i64_type();
        let load = |ty: IntType<'ctx>, address| {
            self.load_collection_memory(ty, address, "collection.value", elements.region)
                .map(BasicValueEnum::into_int_value)
        };
        let (tag, word) = if elements.width == 16 {
            let tag = load(word_type, address)?;
            (tag, load(word_type, self.word_slot_half(address)?)?)
        } else {
            let value = load(self.slot_integer(elements), address)?;
            let word = collection_storage_to_word(&self.builder, self.context, value)?;
            (word, word)
        };
        let present = if elements.nullable {
            let present = build(self.builder.build_int_compare(
                IntPredicate::NE,
                tag,
                word_type.const_zero(),
                "collection.value.present",
            ))?;
            build(self.builder.build_int_z_extend(
                present,
                self.context.i8_type(),
                "collection.value.present.byte",
            ))?
        } else {
            self.context.i8_type().const_int(1, false)
        };
        Ok((present, word))
    }

    fn store_word_element(
        &self,
        collection: PointerValue<'ctx>,
        elements: WordElements,
        address: PointerValue<'ctx>,
        present: Option<IntValue<'ctx>>,
        word: IntValue<'ctx>,
    ) -> Result<(), BackendError> {
        let word_type = self.context.i64_type();
        let store = |address, value: IntValue<'ctx>| {
            self.store_collection_memory(address, value.into(), elements.region)
        };
        if let Some(present) = present {
            self.store_collection_field(
                collection,
                COLLECTION_VALUE_NULLABLE_FIELD,
                self.context.i8_type().const_int(1, false),
            )?;
            if elements.width == 16 {
                let present = build(self.builder.build_int_z_extend(
                    present,
                    word_type,
                    "collection.value.present.word",
                ))?;
                store(address, present)?;
                return store(self.word_slot_half(address)?, word);
            }
        }
        // An absent value of any other width already travels as zero.
        let slot = self.slot_integer(elements);
        let value = if slot.get_bit_width() == 64 {
            word
        } else {
            build(
                self.builder
                    .build_int_truncate(word, slot, "collection.value.storage"),
            )?
        };
        store(address, value)
    }

    fn slot_integer(&self, elements: WordElements) -> IntType<'ctx> {
        match elements.width {
            1 => self.context.i8_type(),
            2 => self.context.i16_type(),
            4 => self.context.i32_type(),
            _ => self.context.i64_type(),
        }
    }

    /// Adds an element at the end, or at the front of a deque. `present` is
    /// given when the element type is nullable.
    pub(super) fn append_word_element(
        &mut self,
        collection: PointerValue<'ctx>,
        definition: &mir::CollectionType,
        front: bool,
        present: Option<IntValue<'ctx>>,
        word: IntValue<'ctx>,
    ) -> Result<(), BackendError> {
        let elements = self.word_elements(definition).filter(|elements| {
            elements.nullable == present.is_some()
                && match elements.kind {
                    mir::CollectionKind::List => !front,
                    mir::CollectionKind::Deque => true,
                    _ => false,
                }
        });
        let Some(elements) = elements else {
            return self.call_append(collection, front, present, word);
        };
        // One function of the program does it for each form of element. The
        // code in every place that appends would make builds slower and run
        // no faster.
        let append = self.declarations.item(Item::Append(AppendForm {
            deque: elements.kind == mir::CollectionKind::Deque,
            width: elements.width,
            nullable: elements.nullable,
            front,
        }))?;
        let mut arguments = vec![collection.into(), word.into()];
        arguments.extend(present.map(BasicMetadataValueEnum::from));
        build(self.builder.build_call(append, &arguments, ""))?;
        Ok(())
    }

    pub(super) fn define_append(
        &self,
        append: FunctionValue<'ctx>,
        form: AppendForm,
    ) -> Result<(), BackendError> {
        let parameter = |index| {
            append
                .get_nth_param(index)
                .ok_or_else(|| backend_failure("collection append has another signature"))
        };
        let present = match form.nullable {
            true => Some(parameter(2)?.into_int_value()),
            false => None,
        };
        let elements = WordElements {
            kind: match form.deque {
                true => mir::CollectionKind::Deque,
                false => mir::CollectionKind::List,
            },
            width: form.width,
            nullable: form.nullable,
            region: MemoryRegion::CollectionValues,
        };
        self.append_word_directly(
            parameter(0)?.into_pointer_value(),
            elements,
            form.front,
            present,
            parameter(1)?.into_int_value(),
        )?;
        build(self.builder.build_return(None))?;
        Ok(())
    }

    fn append_word_directly(
        &self,
        collection: PointerValue<'ctx>,
        elements: WordElements,
        front: bool,
        present: Option<IntValue<'ctx>>,
        word: IntValue<'ctx>,
    ) -> Result<(), BackendError> {
        let one = self
            .context
            .ptr_sized_int_type(self.target_data, None)
            .const_int(1, false);
        let paths = self.begin_collection_paths()?;
        let indexed = self.has_membership_index(collection, elements)?;
        let length = self.collection_length(collection)?;
        let capacity = self.collection_word_field(
            collection,
            COLLECTION_CAPACITY_FIELD,
            "collection.capacity",
        )?;
        let full = build(self.builder.build_int_compare(
            IntPredicate::EQ,
            length,
            capacity,
            "collection.full",
        ))?;
        let leave = match indexed {
            Some(indexed) => build(self.builder.build_or(full, indexed, "collection.leave"))?,
            None => full,
        };
        self.leave_for_runtime(&paths, leave)?;
        let address = if front {
            let head =
                self.collection_word_field(collection, COLLECTION_HEAD_FIELD, "deque.head")?;
            let at_start = build(self.builder.build_int_compare(
                IntPredicate::EQ,
                head,
                head.get_type().const_zero(),
                "deque.head.wraps",
            ))?;
            let after =
                build(
                    self.builder
                        .build_select(at_start, capacity, head, "deque.head.after"),
                )?
                .into_int_value();
            let head = build(self.builder.build_int_sub(after, one, "deque.head.before"))?;
            self.store_collection_field(collection, COLLECTION_HEAD_FIELD, head)?;
            self.word_slot_address(collection, elements, head)?
        } else {
            self.word_element_address(collection, elements, length)?
        };
        self.store_word_element(collection, elements, address, present, word)?;
        let length = build(
            self.builder
                .build_int_nuw_add(length, one, "collection.length.after"),
        )?;
        self.store_collection_field(collection, COLLECTION_LENGTH_FIELD, length)?;
        self.finish_path(paths.done)?;
        self.builder.position_at_end(paths.runtime);
        self.call_append(collection, front, present, word)?;
        self.finish_path(paths.done)?;
        self.builder.position_at_end(paths.done);
        Ok(())
    }

    fn call_append(
        &self,
        collection: PointerValue<'ctx>,
        front: bool,
        present: Option<IntValue<'ctx>>,
        word: IntValue<'ctx>,
    ) -> Result<(), BackendError> {
        let pointer = self.context.ptr_type(AddressSpace::default());
        let word_type = self.context.i64_type();
        if let Some(present) = present {
            let _ = self.call_runtime(
                if front {
                    COLLECTION_PUSH_FRONT_NULLABLE
                } else {
                    COLLECTION_PUSH_NULLABLE
                },
                &[
                    pointer.into(),
                    self.context.i8_type().into(),
                    word_type.into(),
                ],
                None,
                &[collection.into(), present.into(), word.into()],
            )?;
        } else {
            let _ = self.call_runtime(
                if front {
                    COLLECTION_PUSH_FRONT
                } else {
                    COLLECTION_PUSH
                },
                &[pointer.into(), word_type.into()],
                None,
                &[collection.into(), word.into()],
            )?;
        }
        Ok(())
    }

    /// Reads, or removes and returns, the element an access names. The result
    /// is a byte that says whether there is a value, and the value's word.
    pub(super) fn nullable_word_access(
        &mut self,
        collection: PointerValue<'ctx>,
        definition: &mir::CollectionType,
        key: (IntValue<'ctx>, mir::Type),
        access: mir::NullableCollectionAccess,
        removed_key: PointerValue<'ctx>,
    ) -> Result<(IntValue<'ctx>, IntValue<'ctx>), BackendError> {
        use mir::NullableCollectionAccess as Access;
        let place = match access {
            Access::First | Access::PopFront => Some(Place::First),
            Access::Last | Access::Pop | Access::PopBack => Some(Place::Last),
            Access::At => Some(Place::At(key.0)),
            Access::Get | Access::Index | Access::Remove | Access::RemoveAt => None,
        };
        if access == Access::Get {
            return self.keyed_word_get(collection, definition, key, removed_key);
        }
        let removes = access.removes_element();
        let elements = self.word_elements(definition).filter(|elements| {
            !removes
                || match elements.kind {
                    mir::CollectionKind::List => access != Access::PopFront,
                    mir::CollectionKind::Deque => true,
                    _ => false,
                }
        });
        let (Some(elements), Some(place)) = (elements, place) else {
            return self.call_nullable_access(collection, key, access, removed_key);
        };
        let paths = removes.then(|| self.begin_collection_paths()).transpose()?;
        if let Some(paths) = &paths {
            if let Some(indexed) = self.has_membership_index(collection, elements)? {
                self.leave_for_runtime(paths, indexed)?;
            }
        }
        let length = self.collection_length(collection)?;
        let (exists, position) = self.word_place(place, length)?;
        let function = current_function(&self.builder)?;
        let some = self
            .context
            .append_basic_block(function, "collection.element");
        let done = match &paths {
            Some(paths) => paths.done,
            None => self.context.append_basic_block(function, "collection.done"),
        };
        let none = self
            .builder
            .get_insert_block()
            .ok_or_else(|| malformed_mir("collection access has no block"))?;
        build(self.builder.build_conditional_branch(exists, some, done))?;
        self.builder.position_at_end(some);
        let address = self.word_element_address(collection, elements, position)?;
        let (present, word) = self.load_word_element(elements, address)?;
        if removes {
            let one = length.get_type().const_int(1, false);
            if access == Access::PopFront {
                let head =
                    self.collection_word_field(collection, COLLECTION_HEAD_FIELD, "deque.head")?;
                let head = self.wrapped_slot(collection, head, one)?;
                self.store_collection_field(collection, COLLECTION_HEAD_FIELD, head)?;
            }
            let length = build(
                self.builder
                    .build_int_sub(length, one, "collection.length.after"),
            )?;
            self.store_collection_field(collection, COLLECTION_LENGTH_FIELD, length)?;
        }
        let some_end = self.finish_path(done)?;
        let mut present_paths = vec![
            (self.context.i8_type().const_zero().into(), none),
            (present.into(), some_end),
        ];
        let mut word_paths = vec![
            (self.context.i64_type().const_zero().into(), none),
            (word.into(), some_end),
        ];
        let runtime = match &paths {
            Some(paths) => self.keep_runtime_path(paths)?.then_some(paths.runtime),
            None => None,
        };
        if let Some(runtime) = runtime {
            self.builder.position_at_end(runtime);
            let (present, word) =
                self.call_nullable_access(collection, key, access, removed_key)?;
            let end = self.finish_path(done)?;
            present_paths.push((present.into(), end));
            word_paths.push((word.into(), end));
        }
        self.builder.position_at_end(done);
        Ok((
            self.join_paths("collection.present", &present_paths)?
                .into_int_value(),
            self.join_paths("collection.word", &word_paths)?
                .into_int_value(),
        ))
    }

    /// Whether the place holds an element, and its distance from the first.
    fn word_place(
        &self,
        place: Place<'ctx>,
        length: IntValue<'ctx>,
    ) -> Result<(IntValue<'ctx>, IntValue<'ctx>), BackendError> {
        let word = length.get_type();
        Ok(match place {
            Place::First | Place::Last => {
                let exists = build(self.builder.build_int_compare(
                    IntPredicate::NE,
                    length,
                    word.const_zero(),
                    "collection.has-element",
                ))?;
                let position = if matches!(place, Place::First) {
                    word.const_zero()
                } else {
                    build(self.builder.build_int_sub(
                        length,
                        word.const_int(1, false),
                        "collection.last",
                    ))?
                };
                (exists, position)
            }
            Place::At(index) => {
                let bound = collection_storage_to_word(&self.builder, self.context, length)?;
                let exists = build(self.builder.build_int_compare(
                    IntPredicate::ULT,
                    index,
                    bound,
                    "collection.has-element",
                ))?;
                let position = if word.get_bit_width() < 64 {
                    build(
                        self.builder
                            .build_int_truncate(index, word, "collection.position"),
                    )?
                } else {
                    index
                };
                (exists, position)
            }
        })
    }

    fn call_nullable_access(
        &self,
        collection: PointerValue<'ctx>,
        (key, key_type): (IntValue<'ctx>, mir::Type),
        access: mir::NullableCollectionAccess,
        removed_key: PointerValue<'ctx>,
    ) -> Result<(IntValue<'ctx>, IntValue<'ctx>), BackendError> {
        let pointer = self.context.ptr_type(AddressSpace::default());
        let byte = self.context.i8_type();
        let found = self.entry_alloca(byte, "dictionary.get.found")?;
        let access = nullable_collection_access_code(access)
            .ok_or_else(|| malformed_mir("nullable index must use the direct index path"))?;
        let word = self
            .call_runtime(
                COLLECTION_NULLABLE_ACCESS,
                &[
                    pointer.into(),
                    self.context.i64_type().into(),
                    byte.into(),
                    byte.into(),
                    pointer.into(),
                    pointer.into(),
                ],
                Some(self.context.i64_type().into()),
                &[
                    collection.into(),
                    key.into(),
                    self.collection_compare_kind(key_type)?.into(),
                    byte.const_int(u64::from(access), false).into(),
                    found.into(),
                    removed_key.into(),
                ],
            )?
            .ok_or_else(|| backend_failure("nullable collection access produced no result"))?
            .into_int_value();
        let found = build(
            self.builder
                .build_load(byte, found, "dictionary.get.found.value"),
        )?
        .into_int_value();
        Ok((found, word))
    }

    /// Whether an index can be searched for a value of this type without
    /// passing the runtime its kind: equal words are equal values, or the
    /// value is a string.
    /// An index holds 64-bit words, and only 64-bit targets exist.
    fn is_index_key(&self, ty: mir::Type) -> bool {
        self.target_data.get_pointer_byte_size(None) == 8
            && matches!(
                ty,
                mir::Type::String
                    | mir::Type::Scalar(
                        mir::ScalarType::Integer(_)
                            | mir::ScalarType::Bool
                            | mir::ScalarType::Enum(_)
                    )
            )
    }

    /// Searches an index the runtime has built. Leaves for the runtime when
    /// there is none for this question. Ends in a block where the first value
    /// says whether the word was found and the second is its position.
    fn probe_index(
        &self,
        paths: &Paths<'ctx>,
        collection: PointerValue<'ctx>,
        keyed: bool,
        word: IntValue<'ctx>,
        word_type: mir::Type,
    ) -> Result<(IntValue<'ctx>, IntValue<'ctx>), BackendError> {
        let i64_type = self.context.i64_type();
        let byte = self.context.i8_type();
        if word_type == mir::Type::String {
            // The text has to be hashed and compared, which the runtime does,
            // and it builds a missing index first.
            let position = self
                .call_runtime(
                    COLLECTION_STRING_POSITION,
                    &[
                        self.context.ptr_type(AddressSpace::default()).into(),
                        i64_type.into(),
                        byte.into(),
                    ],
                    Some(i64_type.into()),
                    &[
                        collection.into(),
                        word.into(),
                        byte.const_int(u64::from(keyed), false).into(),
                    ],
                )?
                .ok_or_else(|| backend_failure("string search produced no result"))?
                .into_int_value();
            let hit = build(self.builder.build_int_compare(
                IntPredicate::NE,
                position,
                i64_type.const_all_ones(),
                "collection.index.hit",
            ))?;
            return Ok((hit, position));
        }
        let index = self.collection_pointer_field(
            collection,
            COLLECTION_INDEX_FIELD,
            "collection.membership.index",
        )?;
        let missing = build(self.builder.build_is_null(index, "collection.unindexed"))?;
        self.leave_for_runtime(paths, missing)?;
        let flag = |field, name| {
            let address = self.collection_field_address(collection, field)?;
            self.load_collection_memory(byte, address, name, MemoryRegion::CollectionHeader)
                .map(BasicValueEnum::into_int_value)
        };
        let other_kind = build(self.builder.build_int_compare(
            IntPredicate::NE,
            flag(COLLECTION_INDEX_KIND_FIELD, "collection.index.kind")?,
            self.collection_compare_kind(word_type)?,
            "collection.index.other-kind",
        ))?;
        let other_side = build(self.builder.build_int_compare(
            IntPredicate::NE,
            flag(COLLECTION_INDEX_KEYED_FIELD, "collection.index.keyed")?,
            byte.const_int(u64::from(keyed), false),
            "collection.index.other-side",
        ))?;
        let other = build(
            self.builder
                .build_or(other_kind, other_side, "collection.index.other"),
        )?;
        self.leave_for_runtime(paths, other)?;
        let slots = self.collection_word_field(
            collection,
            COLLECTION_INDEX_SLOTS_FIELD,
            "collection.index.slots",
        )?;
        let slots = collection_storage_to_word(&self.builder, self.context, slots)?;
        let one = i64_type.const_int(1, false);
        let mask = build(
            self.builder
                .build_int_sub(slots, one, "collection.index.mask"),
        )?;
        let hash = self.collection_word_hash(word)?;
        let first = build(self.builder.build_and(hash, mask, "collection.index.first"))?;

        let function = current_function(&self.builder)?;
        let before = self
            .builder
            .get_insert_block()
            .ok_or_else(|| malformed_mir("collection search has no block"))?;
        let probe = self
            .context
            .append_basic_block(function, "collection.probe");
        let used = self
            .context
            .append_basic_block(function, "collection.probe.used");
        let next = self
            .context
            .append_basic_block(function, "collection.probe.next");
        let found = self
            .context
            .append_basic_block(function, "collection.probe.done");
        build(self.builder.build_unconditional_branch(probe))?;
        self.builder.position_at_end(probe);
        let slot = build(self.builder.build_phi(i64_type, "collection.index.slot"))?;
        slot.add_incoming(&[(&first, before)]);
        let slot_value = slot.as_basic_value().into_int_value();
        let entry_type = i64_type.array_type(2);
        // SAFETY: the mask keeps the slot inside the table of two-word slots.
        let entry = build(unsafe {
            self.builder.build_in_bounds_gep(
                entry_type,
                index,
                &[slot_value],
                "collection.index.entry",
            )
        })?;
        let position = build(self.builder.build_load(
            i64_type,
            self.word_slot_half(entry)?,
            "collection.index.position",
        ))?
        .into_int_value();
        let empty = build(self.builder.build_int_compare(
            IntPredicate::EQ,
            position,
            i64_type.const_all_ones(),
            "collection.index.empty",
        ))?;
        build(self.builder.build_conditional_branch(empty, found, used))?;
        self.builder.position_at_end(used);
        let stored = build(
            self.builder
                .build_load(i64_type, entry, "collection.index.word"),
        )?
        .into_int_value();
        let same = build(self.builder.build_int_compare(
            IntPredicate::EQ,
            stored,
            word,
            "collection.index.same",
        ))?;
        build(self.builder.build_conditional_branch(same, found, next))?;
        self.builder.position_at_end(next);
        let following = build(self.builder.build_int_add(slot_value, one, "following"))?;
        let following = build(self.builder.build_and(following, mask, "following.slot"))?;
        slot.add_incoming(&[(&following, next)]);
        build(self.builder.build_unconditional_branch(probe))?;
        self.builder.position_at_end(found);
        let bool_type = self.context.bool_type();
        let hit = self
            .join_paths(
                "collection.index.hit",
                &[
                    (bool_type.const_zero().into(), probe),
                    (bool_type.const_all_ones().into(), used),
                ],
            )?
            .into_int_value();
        Ok((hit, position))
    }

    /// The runtime's hash of a word, `mix_bits`.
    fn collection_word_hash(&self, word: IntValue<'ctx>) -> Result<IntValue<'ctx>, BackendError> {
        let i64_type = self.context.i64_type();
        let shift = i64_type.const_int(u64::from(crate::native_abi::COLLECTION_HASH_SHIFT), false);
        let fold = |value: IntValue<'ctx>| {
            let high =
                build(
                    self.builder
                        .build_right_shift(value, shift, false, "collection.hash.high"),
                )?;
            build(self.builder.build_xor(value, high, "collection.hash"))
        };
        let mixed = build(self.builder.build_int_mul(
            fold(word)?,
            i64_type.const_int(crate::native_abi::COLLECTION_HASH_FACTOR, false),
            "collection.hash.mixed",
        ))?;
        fold(mixed)
    }

    fn keyed_word_get(
        &mut self,
        collection: PointerValue<'ctx>,
        definition: &mir::CollectionType,
        key: (IntValue<'ctx>, mir::Type),
        removed_key: PointerValue<'ctx>,
    ) -> Result<(IntValue<'ctx>, IntValue<'ctx>), BackendError> {
        let access = mir::NullableCollectionAccess::Get;
        let elements = self.word_elements(definition).filter(|elements| {
            elements.kind == mir::CollectionKind::Dictionary && self.is_index_key(key.1)
        });
        let Some(elements) = elements else {
            return self.call_nullable_access(collection, key, access, removed_key);
        };
        let paths = self.begin_collection_paths()?;
        let (hit, position) = self.probe_index(&paths, collection, true, key.0, key.1)?;
        let some = self
            .context
            .append_basic_block(current_function(&self.builder)?, "collection.element");
        let none = self
            .builder
            .get_insert_block()
            .ok_or_else(|| malformed_mir("dictionary read has no block"))?;
        build(self.builder.build_conditional_branch(hit, some, paths.done))?;
        self.builder.position_at_end(some);
        let address = self.word_element_address(collection, elements, position)?;
        let (present, word) = self.load_word_element(elements, address)?;
        let some_end = self.finish_path(paths.done)?;
        let mut presents = vec![
            (self.context.i8_type().const_zero().into(), none),
            (present.into(), some_end),
        ];
        let mut words = vec![
            (self.context.i64_type().const_zero().into(), none),
            (word.into(), some_end),
        ];
        if self.keep_runtime_path(&paths)? {
            self.builder.position_at_end(paths.runtime);
            let (present, word) =
                self.call_nullable_access(collection, key, access, removed_key)?;
            let end = self.finish_path(paths.done)?;
            presents.push((present.into(), end));
            words.push((word.into(), end));
        }
        self.builder.position_at_end(paths.done);
        let present = self.join_paths("collection.present", &presents)?;
        let word = self.join_paths("collection.word", &words)?;
        Ok((present.into_int_value(), word.into_int_value()))
    }

    /// Whether a set or a sequence contains a value, or a dictionary a key.
    /// `runtime` makes the same request of the runtime and returns its byte.
    pub(super) fn collection_contains_word(
        &mut self,
        collection: PointerValue<'ctx>,
        definition: &mir::CollectionType,
        keyed: bool,
        word: (IntValue<'ctx>, mir::Type),
        runtime: impl FnOnce(&Self) -> Result<IntValue<'ctx>, BackendError>,
    ) -> Result<IntValue<'ctx>, BackendError> {
        // A deque and the ordered kinds never have an index. A nullable
        // element is compared together with its presence.
        let direct = self.is_index_key(word.1)
            && matches!(
                definition.kind,
                mir::CollectionKind::List
                    | mir::CollectionKind::TypedArray
                    | mir::CollectionKind::Set
                    | mir::CollectionKind::Dictionary
            )
            && (keyed || nullable_payload_type(definition.value).is_none());
        if !direct {
            return runtime(self);
        }
        let paths = self.begin_collection_paths()?;
        let (hit, _) = self.probe_index(&paths, collection, keyed, word.0, word.1)?;
        let hit = build(self.builder.build_int_z_extend(
            hit,
            self.context.i8_type(),
            "collection.contains.byte",
        ))?;
        let mut answers = vec![(hit.into(), self.finish_path(paths.done)?)];
        if self.keep_runtime_path(&paths)? {
            self.builder.position_at_end(paths.runtime);
            let found = runtime(self)?;
            answers.push((found.into(), self.finish_path(paths.done)?));
        }
        self.builder.position_at_end(paths.done);
        Ok(self
            .join_paths("collection.contains", &answers)?
            .into_int_value())
    }

    /// The address of the element a read names, or null when an optional read
    /// finds none. A checked read that finds none reports it in the runtime.
    pub(super) fn borrowed_word_slot(
        &mut self,
        collection: PointerValue<'ctx>,
        definition: &mir::CollectionType,
        key: (IntValue<'ctx>, mir::Type),
        access: mir::NullableCollectionAccess,
        positional: bool,
    ) -> Result<PointerValue<'ctx>, BackendError> {
        use mir::NullableCollectionAccess as Access;
        let by_key = definition.key.is_some()
            && !positional
            && matches!(access, Access::Get | Access::Index);
        let elements = self
            .word_elements(definition)
            .filter(|_| !by_key || self.is_index_key(key.1));
        let place = match access {
            Access::First => Some(Place::First),
            Access::Last => Some(Place::Last),
            Access::At | Access::Index => Some(Place::At(key.0)),
            _ => by_key.then_some(Place::At(key.0)),
        };
        let (Some(elements), Some(place)) = (elements, place) else {
            return self.collection_borrow_slot(collection, key.0, key.1, access, positional);
        };
        let pointer = self.context.ptr_type(AddressSpace::default());
        let paths = self.begin_collection_paths()?;
        let (exists, position) = if by_key {
            self.probe_index(&paths, collection, true, key.0, key.1)?
        } else {
            let length = self.collection_word_field(
                collection,
                COLLECTION_LENGTH_FIELD,
                "collection.length",
            )?;
            self.word_place(place, length)?
        };
        let absent = build(self.builder.build_not(exists, "collection.element.absent"))?;
        let mut none = None;
        if access == Access::Index {
            self.leave_for_runtime(&paths, absent)?;
        } else {
            let some = self
                .context
                .append_basic_block(current_function(&self.builder)?, "collection.element");
            none = self.builder.get_insert_block();
            build(
                self.builder
                    .build_conditional_branch(absent, paths.done, some),
            )?;
            self.builder.position_at_end(some);
        }
        let address = self.word_element_address(collection, elements, position)?;
        let mut slots = vec![(address.into(), self.finish_path(paths.done)?)];
        if let Some(none) = none {
            slots.push((pointer.const_null().into(), none));
        }
        if self.keep_runtime_path(&paths)? {
            self.builder.position_at_end(paths.runtime);
            let address =
                self.collection_borrow_slot(collection, key.0, key.1, access, positional)?;
            if by_key && key.1 != mir::Type::String {
                // The runtime also answers a search that has no index yet.
                slots.push((address.into(), self.finish_path(paths.done)?));
            } else {
                // The element is not there, so the runtime has reported it.
                build(self.builder.build_unreachable())?;
            }
        }
        self.builder.position_at_end(paths.done);
        Ok(self
            .join_paths("collection.slot", &slots)?
            .into_pointer_value())
    }

    /// The key at an offset that iteration has already checked against the
    /// length, or a report from the runtime when the length has changed.
    pub(super) fn collection_key_word(
        &mut self,
        collection: PointerValue<'ctx>,
        offset: IntValue<'ctx>,
    ) -> Result<IntValue<'ctx>, BackendError> {
        let pointer = self.context.ptr_type(AddressSpace::default());
        let word = self.context.i64_type();
        let paths = self.begin_collection_paths()?;
        let length = self.collection_length(collection)?;
        let (exists, position) = self.word_place(Place::At(offset), length)?;
        let absent = build(self.builder.build_not(exists, "collection.key.absent"))?;
        self.leave_for_runtime(&paths, absent)?;
        let keys =
            self.collection_pointer_field(collection, COLLECTION_KEYS_FIELD, "collection.keys")?;
        // SAFETY: a keyed collection has one key word for each element.
        let address = build(unsafe {
            self.builder
                .build_in_bounds_gep(word, keys, &[position], "collection.key.address")
        })?;
        let direct = build(self.builder.build_load(word, address, "collection.key"))?;
        self.finish_path(paths.done)?;
        self.builder.position_at_end(paths.runtime);
        let usize_type = self.context.ptr_sized_int_type(self.target_data, None);
        let _ = self.call_runtime(
            COLLECTION_KEY_AT,
            &[pointer.into(), pointer.into(), usize_type.into()],
            Some(word.into()),
            &[self.current_frame.into(), collection.into(), offset.into()],
        )?;
        build(self.builder.build_unreachable())?;
        self.builder.position_at_end(paths.done);
        Ok(direct.into_int_value())
    }
}
