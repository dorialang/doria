//! Collections written as PHP.
//!
//! Each collection type has one PHP storage, chosen from its kind and
//! whether its elements compare through core value operations:
//!
//! - a list, a typed array or a set of primitives or enum cases is a PHP
//!   list;
//! - a dictionary with primitive keys is a PHP array from key to value, and
//!   one keyed by enum cases is a PHP array from each case's name to value,
//!   since PHP's array keys take no enum objects;
//! - a deque, a sorted dictionary, a sorted set and a priority queue are
//!   objects of the shared runtime's classes of those names;
//! - a collection whose elements compare through Doria code (Decision
//!   0096) is a `__DoriaCoreCollection`, a positional store: MIR computes
//!   every hash, comparison and position and names the storage operation.
//!
//! A PHP array is a value, so a writable borrow of a collection binds a
//! PHP reference to the collection's place.

use super::body::Walk;
use super::{malformed, Context, Emit};
use crate::mir::{
    self, CollectionKind, CollectionMembershipOp, CollectionMutationOp, CollectionTypeId,
    CoreCollectionOperation, LocalId, NullableCollectionAccess, Rvalue, ScalarType, Type,
};
use crate::source::Span;

/// The PHP storage of a collection type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Storage {
    /// A PHP list: a list, a typed array or a set of primitives or enum
    /// cases.
    List,
    /// A PHP array from key to value.
    Map,
    Deque,
    SortedDictionary,
    SortedSet,
    PriorityQueue,
    /// A `__DoriaCoreCollection` positional store.
    Core,
    Bytes,
    ForeignString,
    /// A `__DoriaArrayRegion` viewing the elements of a `T[]`: the storage
    /// of a region local, never of a collection.
    Region,
}

impl Storage {
    pub(super) fn of(collection: &mir::CollectionType) -> Self {
        if collection.uses_core_operations() {
            return Self::Core;
        }
        match collection.kind {
            CollectionKind::List | CollectionKind::TypedArray | CollectionKind::Set => Self::List,
            CollectionKind::Dictionary => Self::Map,
            CollectionKind::Deque => Self::Deque,
            CollectionKind::SortedDictionary => Self::SortedDictionary,
            CollectionKind::SortedSet => Self::SortedSet,
            CollectionKind::PriorityQueue => Self::PriorityQueue,
            CollectionKind::Bytes => Self::Bytes,
            CollectionKind::ForeignString(_) => Self::ForeignString,
        }
    }

    /// Whether the storage is a PHP array, a value PHP copies on write.
    pub(super) fn is_array(self) -> bool {
        matches!(self, Self::List | Self::Map)
    }

    /// The PHP type declaration of the storage.
    pub(super) fn type_hint(self) -> &'static str {
        match self {
            Self::List | Self::Map => "array",
            Self::Deque => "Deque",
            Self::SortedDictionary => "SortedDictionary",
            Self::SortedSet => "SortedSet",
            Self::PriorityQueue => "PriorityQueue",
            Self::Core => "__DoriaCoreCollection",
            Self::Bytes => "__DoriaBytes",
            Self::ForeignString => "__DoriaForeignString",
            Self::Region => "__DoriaArrayRegion",
        }
    }

    /// The mode a core store records for its kind.
    fn core_mode(kind: CollectionKind) -> u8 {
        match kind {
            CollectionKind::Dictionary => 1,
            CollectionKind::SortedSet => 2,
            CollectionKind::SortedDictionary => 3,
            CollectionKind::PriorityQueue => 4,
            _ => 0,
        }
    }
}

impl<'a> Context<'a> {
    pub(super) fn collection_type(&self, id: CollectionTypeId) -> Emit<&'a mir::CollectionType> {
        match self.program.collection_types.get(id.0) {
            Some(collection) => Ok(collection),
            None => malformed(format!("MIR names missing collection#{}", id.0)),
        }
    }

    /// Whether dropping a collection of `id` runs Doria code: dropping one
    /// of its keys or values does.
    pub(super) fn collection_has_cleanup(&self, id: CollectionTypeId) -> bool {
        self.collection_type(id).is_ok_and(|collection| {
            self.has_cleanup(&collection.value)
                || collection.key.is_some_and(|key| self.has_cleanup(&key))
        })
    }
}

/// Whether a comparator orders 64-bit unsigned integers, which PHP holds as
/// their bits in a signed integer.
fn unsigned(collection: &mir::CollectionType) -> bool {
    collection.comparator == Some(mir::CollectionComparator::UnsignedInteger(64))
}

impl<'a> Walk<'_, 'a> {
    fn collection_local_type(&self, local: LocalId) -> Emit<&'a mir::CollectionType> {
        match self.function.locals.get(local.0).map(|local| local.ty) {
            Some(Type::Collection(id) | Type::NullableCollection(id)) => {
                self.context.collection_type(id)
            }
            _ => malformed(format!("local{} is not a collection", local.0)),
        }
    }

    /// How PHP holds the collection whose elements `local` reaches: the
    /// collection's own storage, or the region object that views the
    /// elements of a `T[]`.
    pub(super) fn storage_of(&self, local: LocalId) -> Emit<(Storage, &'a mir::CollectionType)> {
        if let Some(Type::Region(region)) = self.function.locals.get(local.0).map(|local| local.ty)
        {
            let Some(array) = region.array else {
                return malformed(format!("local{} views bytes, not elements", local.0));
            };
            return Ok((Storage::Region, self.context.collection_type(array)?));
        }
        let collection = self.collection_local_type(local)?;
        match Storage::of(collection) {
            // Doria code reads no element of a foreign string.
            Storage::ForeignString => malformed("code reads an element of a foreign string"),
            storage => Ok((storage, collection)),
        }
    }

    /// The source location arguments a runtime helper reports a panic at.
    pub(super) fn site_arguments(&self, span: Span) -> String {
        format!(
            "{}, {}, {}",
            self.location(span, span.start),
            self.location(span, span.end),
            self.callable
        )
    }

    /// An empty collection of `id`.
    fn empty_collection(&self, id: CollectionTypeId) -> Emit<String> {
        let collection = self.context.collection_type(id)?;
        Ok(match Storage::of(collection) {
            Storage::List | Storage::Map => "[]".into(),
            Storage::Deque => "new Deque()".into(),
            Storage::SortedDictionary => format!("new SortedDictionary({})", unsigned(collection)),
            Storage::SortedSet => format!("new SortedSet({})", unsigned(collection)),
            Storage::PriorityQueue => format!("new PriorityQueue({})", unsigned(collection)),
            Storage::Core => format!(
                "__DoriaCoreCollection::positional({})",
                Storage::core_mode(collection.kind)
            ),
            Storage::Bytes => format!("__DoriaBytes::allocate(0, 0, 0, {})", self.callable),
            Storage::ForeignString => return malformed("a foreign string is built empty"),
            Storage::Region => return malformed("a region owns no storage"),
        })
    }

    pub(super) fn collection(&mut self, value: &mir::CollectionExpression) -> Emit<String> {
        use mir::CollectionExpression as E;
        match value {
            E::Local {
                local, transfer, ..
            } => self.operand_local(*local, *transfer),
            E::Property {
                object, property, ..
            } => self.property(*object, *property),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            E::Literal {
                collection,
                entries,
            } => self.literal(*collection, entries),
            E::Fill {
                collection,
                value,
                count,
                count_span,
            } => {
                // MIR validation fills lists and typed arrays only.
                if !matches!(
                    Storage::of(self.context.collection_type(*collection)?),
                    Storage::List
                ) {
                    return malformed("a fill builds a collection other than a list");
                }
                let value = self.rvalue(value)?;
                let count = self.integer(count)?;
                Ok(format!(
                    "__doria_collection_fill({value}, {count}, {})",
                    self.site_arguments(*count_span)
                ))
            }
            E::ConstructionCapacity {
                collection,
                count,
                count_span,
            } => {
                let count = self.integer(count)?;
                let empty = self.empty_collection(*collection)?;
                Ok(format!(
                    "__doria_collection_capacity({empty}, {count}, {})",
                    self.site_arguments(*count_span)
                ))
            }
            E::FinishConstruction { collection, source } => {
                let source = self.operand_local(*source, true)?;
                Ok(
                    match Storage::of(self.context.collection_type(*collection)?) {
                        Storage::List | Storage::Map | Storage::Deque | Storage::Core => source,
                        _ => format!("{source}->finish()"),
                    },
                )
            }
            E::Index {
                source,
                index,
                positional,
                index_span,
                transfer,
                ..
            } => self.element(*source, index, *positional, *transfer, *index_span),
            E::From {
                collection,
                source,
                transfer,
                algebra,
            } => self.convert(*collection, *source, *transfer, *algebra),
            // A view object holds its collection, and a cursor its source.
            E::InterfaceReceiver { receiver, .. } => {
                Ok(format!("{}->value", self.local(*receiver)?))
            }
            E::IteratorSource { receiver, .. } => Ok(format!("{}->source", self.local(*receiver)?)),
            E::SharedAccessPayload { access, .. } => {
                let handle = self.local(*access)?;
                Ok(self.shared_payload(&handle, false))
            }
            E::FromBytes { source, .. } => Ok(format!("{}->toArray()", self.local(*source)?)),
            E::BytesFromArray { source, .. } => Ok(format!(
                "__DoriaBytes::fromArray({}, 0, 0, {})",
                self.local(*source)?,
                self.callable
            )),
            E::BytesAllocate {
                length,
                length_span,
                ..
            } => self.bytes_allocate(length, *length_span),
            E::ReadFileBytes { .. } | E::ReadStdinBytes { .. } => {
                malformed("MIR reads bytes through checked I/O")
            }
            E::ForeignString {
                collection,
                text,
                span,
            } => self.foreign_string(*collection, text, Some(*span)),
            E::StringIntrinsic { call, .. } => self.string_intrinsic(call),
        }
    }

    pub(super) fn nullable_collection(
        &mut self,
        value: &mir::NullableCollectionExpression,
    ) -> Emit<String> {
        use mir::NullableCollectionExpression as E;
        match value {
            E::Null(_) => Ok("null".into()),
            E::Collection(value) => self.collection(value),
            E::Local {
                local, transfer, ..
            } => self.operand_local(*local, *transfer),
            E::Property {
                object, property, ..
            } => self.property(*object, *property),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            E::Coalesce { left, right, .. } => {
                let left = self.nullable_collection(left)?;
                let right = self.nullable_collection(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            E::Index {
                source,
                index,
                positional,
                index_span,
                transfer,
                ..
            } => self.element(*source, index, *positional, *transfer, *index_span),
            E::CollectionGet {
                source,
                key,
                index_span,
                access,
                ..
            } => self.optional_element(*source, key, *access, *index_span),
            E::TryForeignString { collection, text } => {
                self.foreign_string(*collection, text, None)
            }
        }
    }

    /// A collection literal.
    fn literal(&mut self, id: CollectionTypeId, entries: &[mir::CollectionEntry]) -> Emit<String> {
        let collection = self.context.collection_type(id)?;
        let storage = Storage::of(collection);
        let mut written = Vec::with_capacity(entries.len());
        for entry in entries {
            let value = self.rvalue(&entry.value)?;
            written.push(match &entry.key {
                Some(key) => {
                    let key = self.rvalue(key)?;
                    match storage {
                        Storage::Map => format!("{} => {value}", self.key_in(collection, key)?),
                        _ => format!("[{key}, {value}]"),
                    }
                }
                None => value,
            });
        }
        let list = format!("[{}]", written.join(", "));
        Ok(match storage {
            Storage::List if collection.kind == CollectionKind::Set => {
                format!("__doria_primitive_set_from({list})")
            }
            Storage::List | Storage::Map => list,
            Storage::Deque => format!("Deque::from({list})"),
            Storage::SortedDictionary => {
                format!(
                    "SortedDictionary::fromPairs({list}, {})",
                    unsigned(collection)
                )
            }
            Storage::SortedSet => format!("SortedSet::from({list}, {})", unsigned(collection)),
            Storage::PriorityQueue => {
                format!("PriorityQueue::from({list}, {})", unsigned(collection))
            }
            Storage::Core if entries.is_empty() => self.empty_collection(id)?,
            Storage::Core => return malformed("a core collection literal has entries"),
            Storage::Bytes => format!("__DoriaBytes::fromArray({list}, 0, 0, {})", self.callable),
            Storage::ForeignString => return malformed("a foreign string is a literal"),
            Storage::Region => return malformed("a region owns no storage"),
        })
    }

    /// A collection built from another: a conversion, or a set algebra
    /// result.
    fn convert(
        &mut self,
        id: CollectionTypeId,
        source: LocalId,
        transfer: bool,
        algebra: Option<(mir::SetAlgebraOp, LocalId)>,
    ) -> Emit<String> {
        let target = self.context.collection_type(id)?;
        let target_storage = Storage::of(target);
        let (source_storage, _) = self.storage_of(source)?;
        // MIR validation converts sequences and dictionaries into ordered
        // and hashed collections, none of them core collections.
        if matches!(
            target_storage,
            Storage::Core | Storage::Bytes | Storage::ForeignString
        ) || source_storage == Storage::Core
        {
            return malformed("a conversion builds or reads a core, byte or foreign collection");
        }
        let source = self.operand_local(source, transfer)?;
        if let Some((op, right)) = algebra {
            let right = self.local(right)?;
            let operation = match op {
                mir::SetAlgebraOp::Union => "union",
                mir::SetAlgebraOp::Intersect => "intersect",
                mir::SetAlgebraOp::Difference => "difference",
            };
            return Ok(match target_storage {
                Storage::SortedSet => format!("{source}->{operation}({right})"),
                _ => format!("__doria_set_{operation}({source}, {right})"),
            });
        }
        let pairs = format!("__doria_collection_pairs({source})");
        Ok(match target_storage {
            Storage::List if target.kind == CollectionKind::Set => {
                format!("__doria_primitive_set_from(__doria_collection_values({source}))")
            }
            Storage::List => format!("__doria_collection_values({source})"),
            Storage::Map => format!("__doria_collection_map({pairs})"),
            Storage::Deque => format!("Deque::from(__doria_collection_values({source}))"),
            Storage::SortedDictionary => {
                format!("SortedDictionary::fromPairs({pairs}, {})", unsigned(target))
            }
            Storage::SortedSet => format!(
                "SortedSet::from(__doria_collection_values({source}), {})",
                unsigned(target)
            ),
            Storage::PriorityQueue => format!(
                "PriorityQueue::from(__doria_collection_values({source}), {})",
                unsigned(target)
            ),
            Storage::Core | Storage::Bytes | Storage::ForeignString | Storage::Region => {
                unreachable!()
            }
        })
    }

    /// The element at `index`: a key of a keyed collection, else a
    /// position, or a position of any collection when `positional`. A
    /// transferring read removes the element.
    pub(super) fn element(
        &mut self,
        collection: LocalId,
        index: &Rvalue,
        positional: bool,
        remove: bool,
        span: Span,
    ) -> Emit<String> {
        let (storage, definition) = self.storage_of(collection)?;
        let keyed = definition.key.is_some() && !positional;
        let mut index = self.rvalue(index)?;
        if keyed {
            index = self.key_in(definition, index)?;
        }
        let values = self.local(collection)?;
        let site = self.site_arguments(span);
        Ok(match (storage, remove) {
            (Storage::Map, false) if positional => {
                format!("__doria_collection_value_at({values}, {index})")
            }
            (Storage::Map, true) if positional => {
                format!("__doria_collection_take_at({values}, {index})")
            }
            (Storage::List | Storage::Map, false) => {
                format!("__doria_collection_index({values}, {index}, {keyed}, {site})")
            }
            (Storage::SortedDictionary, false) if keyed => {
                format!("__doria_collection_index({values}, {index}, true, {site})")
            }
            (Storage::Bytes, false) => format!("{values}->get({index}, {site})"),
            (Storage::Bytes, true) => return malformed("a byte is never removed from Bytes"),
            (Storage::Region, false) => format!("{values}->get({index}, {site})"),
            (Storage::Region, true) => return malformed("a region gives up an element"),
            (Storage::List | Storage::Map, true) => {
                format!("__doria_collection_remove({values}, {index}, {keyed}, {site})")
            }
            (Storage::SortedDictionary, true) if keyed => {
                format!("{values}->take({index}, {site})")
            }
            (_, false) => format!("{values}->valueAt({index}, {site})"),
            (_, true) => format!("{values}->takeAt({index}, {site})"),
        })
    }

    /// A reference-capable place for the element at `index`, for a
    /// writable borrow of it.
    pub(super) fn element_place(
        &mut self,
        collection: LocalId,
        index: &Rvalue,
        positional: bool,
        span: Span,
    ) -> Emit<String> {
        let index = self.rvalue(index)?;
        self.element_place_at(collection, index, positional, span)
    }

    /// `element_place` at the position or key the PHP expression `index`
    /// gives.
    pub(super) fn element_place_at(
        &mut self,
        collection: LocalId,
        mut index: String,
        positional: bool,
        span: Span,
    ) -> Emit<String> {
        let (storage, definition) = self.storage_of(collection)?;
        let keyed = definition.key.is_some() && !positional;
        if keyed {
            index = self.key_in(definition, index)?;
        }
        let values = self.local(collection)?;
        let site = self.site_arguments(span);
        // An element with a C layout may lie in foreign memory, which PHP
        // reads and writes whole.
        let foreign = storage == Storage::Region
            && crate::native_abi::foreign_element_layout(definition.value).is_some();
        Ok(match storage {
            Storage::Region if !foreign => format!("{values}->place({index}, {site})"),
            Storage::Bytes | Storage::Region => {
                // The element is lent through a slot the statement writes
                // back.
                let position = self.temporary("loan_index");
                let slot = self.temporary("loan");
                self.loans.push(super::body::Loan {
                    setup: vec![
                        format!("${position} = {index};"),
                        format!("${slot} = {values}->get(${position}, {site});"),
                    ],
                    writeback: format!("{values}->set(${position}, ${slot}, {site});"),
                });
                format!("${slot}")
            }
            Storage::Map if positional => format!("__doria_collection_place_at({values}, {index})"),
            Storage::List | Storage::Map => {
                format!("__doria_collection_place({values}, {index}, {keyed}, {site})")
            }
            Storage::SortedDictionary if keyed => {
                format!("{values}->placeOf({index}, {site})")
            }
            _ => format!("{values}->place({index}, {site})"),
        })
    }

    /// An element that may be absent: null when it is.
    pub(super) fn optional_element(
        &mut self,
        collection: LocalId,
        key: &Rvalue,
        access: NullableCollectionAccess,
        span: Span,
    ) -> Emit<String> {
        let (storage, definition) = self.storage_of(collection)?;
        let values = self.local(collection)?;
        let keyed = definition.key.is_some();
        let site = self.site_arguments(span);
        use NullableCollectionAccess as A;
        Ok(match access {
            A::First => format!("__doria_collection_first({values})"),
            A::Last => format!("__doria_collection_last({values})"),
            A::Pop if storage == Storage::List => format!("array_pop({values})"),
            A::Pop => format!("{values}->pop()"),
            A::PopFront => format!("{values}->popFront()"),
            A::PopBack => format!("{values}->popBack()"),
            A::Get | A::Index | A::Remove | A::RemoveAt | A::At => {
                let mut key = self.rvalue(key)?;
                if definition.access_key_type(access) == definition.key {
                    key = self.key_in(definition, key)?;
                }
                match (access, storage) {
                    (A::Get, Storage::List | Storage::Map) => format!("({values}[{key}] ?? null)"),
                    (A::Get, Storage::SortedDictionary) => format!("{values}->get({key})"),
                    (A::Index, Storage::List | Storage::Map | Storage::SortedDictionary) => {
                        format!("__doria_collection_index({values}, {key}, {keyed}, {site})")
                    }
                    (A::Index | A::At, Storage::Region) => format!("{values}->get({key}, {site})"),
                    (A::At, _) => format!("__doria_collection_at({values}, {key})"),
                    (A::Remove, Storage::Map) => {
                        format!("__doria_dictionary_take({values}, {key})")
                    }
                    (A::Remove, Storage::SortedDictionary) => format!("{values}->remove({key})"),
                    (A::RemoveAt, Storage::List | Storage::Map) => {
                        format!("__doria_collection_remove({values}, {key}, false, {site})")
                    }
                    (A::RemoveAt, _) => format!("{values}->takeAt({key}, {site})"),
                    // MIR validation looks keys up in dictionaries, and in
                    // lists by position, and in a core collection only
                    // through core operations.
                    _ => return malformed("a key lookup names a collection without keys"),
                }
            }
        })
    }

    /// The key at `offset` in a keyed collection's order.
    pub(super) fn key_at(&mut self, collection: LocalId, offset: &Rvalue) -> Emit<String> {
        let (storage, _) = self.storage_of(collection)?;
        let offset = self.rvalue(offset)?;
        let values = self.local(collection)?;
        let key = match storage {
            Storage::Map => format!("__doria_collection_key_at({values}, {offset})"),
            _ => format!("{values}->keyAt({offset})"),
        };
        Ok(self.key_out(collection, &key)?.unwrap_or(key))
    }

    /// A key of `collection` as its PHP array stores it: the case's name
    /// for an enum case, else the key itself.
    fn key_in(&self, collection: &mir::CollectionType, key: String) -> Emit<String> {
        if Storage::of(collection) != Storage::Map
            || !matches!(collection.key, Some(Type::Scalar(ScalarType::Enum(_))))
        {
            return Ok(key);
        }
        // PHP reads `->name` of any variable, constant or member access;
        // another expression is parenthesized first.
        let plain = key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_$\\:->".contains(c));
        Ok(if plain {
            format!("{key}->name")
        } else {
            format!("({key})->name")
        })
    }

    /// The key PHP read as `key` from `collection`'s storage, as Doria
    /// holds it, when the storage holds it otherwise: a PHP array stores an
    /// integer-like string key and a bool key as an integer, and an enum
    /// case as its name.
    pub(super) fn key_out(&self, collection: LocalId, key: &str) -> Emit<Option<String>> {
        let (storage, definition) = self.storage_of(collection)?;
        if storage != Storage::Map {
            return Ok(None);
        }
        Ok(match definition.key {
            Some(Type::String) => Some(format!("(string) {key}")),
            Some(Type::Scalar(ScalarType::Bool)) => Some(format!("(bool) {key}")),
            Some(Type::Scalar(ScalarType::Enum(id))) => Some(format!(
                "{}::{{{key}}}",
                self.context.names.enum_symbol(id)?
            )),
            _ => None,
        })
    }

    /// The PHP enum whose case names key `collection`'s PHP array, if any.
    pub(super) fn key_enum(&self, collection: &mir::CollectionType) -> Emit<Option<String>> {
        match (Storage::of(collection), collection.key) {
            (Storage::Map, Some(Type::Scalar(ScalarType::Enum(id)))) => {
                Ok(Some(self.context.names.enum_symbol(id)?))
            }
            _ => Ok(None),
        }
    }

    pub(super) fn collection_length(&self, collection: LocalId) -> Emit<String> {
        self.storage_of(collection)?;
        Ok(format!("count({})", self.local(collection)?))
    }

    pub(super) fn collection_has(
        &mut self,
        collection: LocalId,
        value: &Rvalue,
        op: CollectionMembershipOp,
    ) -> Emit<String> {
        let (storage, definition) = self.storage_of(collection)?;
        let needle = self.rvalue(value)?;
        let values = self.local(collection)?;
        Ok(match (op, storage) {
            (CollectionMembershipOp::Contains, Storage::Map) if definition.key.is_some() => {
                format!(
                    "array_key_exists({}, {values})",
                    self.key_in(definition, needle)?
                )
            }
            (CollectionMembershipOp::Contains, Storage::SortedDictionary) => {
                format!("{values}->containsKey({needle})")
            }
            (CollectionMembershipOp::Contains | CollectionMembershipOp::ContainsValue, _) => {
                format!("__doria_collection_contains({values}, {needle})")
            }
            (CollectionMembershipOp::Add, Storage::List) => {
                format!("__doria_set_add({values}, {needle})")
            }
            (CollectionMembershipOp::Add, Storage::SortedSet) => {
                format!("{values}->add({needle})")
            }
            (CollectionMembershipOp::Remove, Storage::List) => {
                format!("__doria_list_remove({values}, {needle})")
            }
            (CollectionMembershipOp::Remove, Storage::SortedSet | Storage::Deque) => {
                format!("{values}->remove({needle})")
            }
            // MIR validation adds to sets and removes from lists and sets,
            // and changes a core collection through core operations only.
            _ => return malformed("a membership operation changes a collection of another kind"),
        })
    }

    pub(super) fn collection_index_of(
        &mut self,
        collection: LocalId,
        value: &Rvalue,
    ) -> Emit<String> {
        self.storage_of(collection)?;
        let needle = self.rvalue(value)?;
        let values = self.local(collection)?;
        Ok(format!("__doria_collection_index_of({values}, {needle})"))
    }

    pub(super) fn collection_statement(&mut self, statement: &mir::Statement) -> Emit<()> {
        use mir::Statement as S;
        match statement {
            S::CollectionAdd {
                span,
                collection,
                value,
                index,
                op,
            } => {
                let (storage, definition) = self.storage_of(*collection)?;
                let values = self.local(*collection)?;
                let index = index.as_ref().map(|index| self.rvalue(index)).transpose()?;
                let value = self.rvalue(value)?;
                let line = match (op, storage) {
                    (CollectionMutationOp::Initialize, Storage::List | Storage::Map) => match index
                    {
                        Some(key) => {
                            format!("{values}[{}] = {value};", self.key_in(definition, key)?)
                        }
                        None => format!("{values}[] = {value};"),
                    },
                    (CollectionMutationOp::Initialize, _) => format!(
                        "{values}->initialize({}, {value});",
                        index.unwrap_or_else(|| "null".into())
                    ),
                    (CollectionMutationOp::Add, Storage::List)
                        if definition.kind == CollectionKind::Set =>
                    {
                        format!("__doria_set_add({values}, {value});")
                    }
                    (
                        CollectionMutationOp::Add
                        | CollectionMutationOp::Push
                        | CollectionMutationOp::PushBack,
                        Storage::List,
                    ) => format!("{values}[] = {value};"),
                    (CollectionMutationOp::Add, Storage::SortedSet) => {
                        format!("{values}->add({value});")
                    }
                    (CollectionMutationOp::Push, Storage::PriorityQueue) => {
                        format!("{values}->push({value});")
                    }
                    (CollectionMutationOp::PushFront, Storage::Deque) => {
                        format!("{values}->pushFront({value});")
                    }
                    (
                        CollectionMutationOp::PushBack | CollectionMutationOp::Push,
                        Storage::Deque,
                    ) => {
                        format!("{values}->pushBack({value});")
                    }
                    (CollectionMutationOp::InsertAt, Storage::List) => format!(
                        "__doria_list_insert({values}, {}, {value}, {});",
                        index.unwrap_or_default(),
                        self.site_arguments(*span)
                    ),
                    (CollectionMutationOp::Remove, Storage::List) => {
                        format!("__doria_list_remove({values}, {value});")
                    }
                    (CollectionMutationOp::Remove, Storage::SortedSet | Storage::Deque) => {
                        format!("{values}->remove({value});")
                    }
                    // MIR validation matches each mutation to its collection
                    // kind and changes a core collection through core
                    // operations only.
                    _ => {
                        return malformed(
                            "a collection mutation changes a collection of another kind",
                        )
                    }
                };
                self.line(&line);
            }
            S::CollectionSet {
                index_span,
                collection,
                key,
                value,
            } => {
                let (storage, definition) = self.storage_of(*collection)?;
                // MIR validation assigns keys of dictionaries other than
                // core collections.
                if !matches!(storage, Storage::Map | Storage::SortedDictionary) {
                    return malformed("a keyed assignment changes a collection without keys");
                }
                let values = self.local(*collection)?;
                let key = self.rvalue(key)?;
                let key = self.key_in(definition, key)?;
                let value = self.rvalue(value)?;
                self.line(&format!(
                    "__doria_collection_set({values}, {key}, {value}, true, {});",
                    self.site_arguments(*index_span)
                ));
            }
            S::AssignCollectionIndex {
                index_span,
                collection,
                index,
                positional,
                value,
            } => {
                let (storage, definition) = self.storage_of(*collection)?;
                let keyed = definition.key.is_some() && !positional;
                let values = self.local(*collection)?;
                let mut index = self.rvalue(index)?;
                if keyed {
                    index = self.key_in(definition, index)?;
                }
                let value = self.rvalue(value)?;
                let site = self.site_arguments(*index_span);
                self.line(&match storage {
                    // A positional write in a keyed store replaces the
                    // value at that position, whatever its key.
                    Storage::Map if *positional => {
                        format!("__doria_collection_set_at({values}, {index}, {value});")
                    }
                    Storage::SortedDictionary if *positional => {
                        format!("{values}->setAt({index}, {value}, {site});")
                    }
                    Storage::List | Storage::Map | Storage::SortedDictionary => format!(
                        "__doria_collection_set({values}, {index}, {value}, {keyed}, {site});"
                    ),
                    Storage::Bytes | Storage::Region => {
                        format!("{values}->set({index}, {value}, {site});")
                    }
                    _ => format!("{values}->setAt({index}, {value}, {site});"),
                });
            }
            S::CollectionClear { collection, .. } => {
                let (storage, _) = self.storage_of(*collection)?;
                let values = self.local(*collection)?;
                self.line(&if storage.is_array() {
                    format!("__doria_collection_clear({values});")
                } else {
                    format!("{values}->clear();")
                });
            }
            S::DropCollection { local, collection } => {
                if self.context.collection_has_cleanup(*collection) {
                    let local = self.local(*local)?;
                    self.line(&format!("__doria_drop_value({local});"));
                }
            }
            S::CoreCollection {
                collection,
                operation,
            } => self.core_operation(*collection, operation)?,
            S::AdvanceCollectionIterator { receiver, .. } => {
                let cursor = self.local(*receiver)?;
                self.line(&format!("{cursor}->__doriaAdvance();"));
            }
            _ => return malformed("not a collection statement"),
        }
        Ok(())
    }

    /// One positional operation of a core store, whose position, key and
    /// hash MIR computed.
    fn core_operation(
        &mut self,
        collection: LocalId,
        operation: &CoreCollectionOperation,
    ) -> Emit<()> {
        let values = self.local(collection)?;
        use CoreCollectionOperation as Op;
        match operation {
            Op::Insert {
                position,
                key,
                value,
                hash,
                ..
            } => {
                let position = self.local(*position)?;
                let key = match key {
                    Some(key) => self.operand_local(*key, true)?,
                    None => "null".into(),
                };
                let value = self.operand_local(*value, true)?;
                let hash = match hash {
                    Some(hash) => self.local(*hash)?,
                    None => "null".into(),
                };
                self.line(&format!(
                    "{values}->insertAt({position}, {key}, {value}, {hash});"
                ));
            }
            Op::Remove {
                position,
                key,
                value,
            } => {
                let position = self.local(*position)?;
                let removed = self.temporary("removed");
                self.line(&format!("${removed} = {values}->removeAt({position});"));
                if let Some(key) = key {
                    let key = self.local(*key)?;
                    self.line(&format!("{key} = ${removed}[0];"));
                }
                let value = self.local(*value)?;
                self.line(&format!("{value} = ${removed}[1];"));
            }
            Op::Swap { left, right } => {
                let left = self.local(*left)?;
                let right = self.local(*right)?;
                self.line(&format!("{values}->swapAt({left}, {right});"));
            }
            Op::KeyAt { position, target } => {
                let position = self.local(*position)?;
                let target = self.local(*target)?;
                self.line(&format!("{target} = {values}->keyAt({position});"));
            }
            Op::ValueAt { position, target } => {
                let position = self.local(*position)?;
                let writable = self
                    .function
                    .locals
                    .get(target.0)
                    .is_some_and(|local| local.writable && !local.owned);
                let target = self.local(*target)?;
                if writable {
                    self.line(&format!("{target} = &{values}->place({position});"));
                } else {
                    self.line(&format!("{target} = {values}->valueAt({position});"));
                }
            }
            Op::Exchange {
                position,
                value,
                previous,
                ..
            } => {
                let position = self.local(*position)?;
                let value = self.operand_local(*value, true)?;
                let previous = self.local(*previous)?;
                self.line(&format!(
                    "{previous} = {values}->exchange({position}, {value});"
                ));
            }
            Op::HashNext {
                hash,
                previous,
                target,
            } => {
                let hash = self.local(*hash)?;
                let previous = self.local(*previous)?;
                let target = self.local(*target)?;
                self.line(&format!(
                    "{target} = {values}->hashNext({hash}, {previous});"
                ));
            }
            Op::HashPosition { slot, target } => {
                let slot = self.local(*slot)?;
                let target = self.local(*target)?;
                self.line(&format!("{target} = {values}->hashPosition({slot});"));
            }
            Op::RequireKey { position } => {
                let position = self.local(*position)?;
                self.line(&format!(
                    "if ({position} < 0) {{ __doria_panic_at_current_site(\"P1312\"); }}"
                ));
            }
        }
        Ok(())
    }
}

/// PHP helpers PHP output from MIR calls on collections.
pub(in crate::codegen_php) const RUNTIME: &str = r#"
/** A collection's keys or values, in order, as `foreach` reads them. */
function __doria_collection_projection(mixed $collection, bool $keys): iterable
{
    if (is_array($collection)) { return $keys ? array_keys($collection) : array_values($collection); }
    return $keys ? $collection->keys : $collection->values;
}

function __doria_collection_missing(array $values, int|string $key, bool $dictionary, int $start, int $end, string $callable): never
{
    __doria_panic($dictionary ? "P1312" : "P1310", $start, $end, null, $callable,
        $dictionary ? [] : ["index" => [1, $key], "length" => [2, count($values)]]);
}

// A writable borrow of an element binds a PHP reference to its slot.
function &__doria_collection_place(array|SortedDictionary &$values, int|string $key, bool $dictionary, int $start, int $end, string $callable): mixed
{
    if ($values instanceof SortedDictionary) {
        $place = &$values->placeOf($key, $start, $end, $callable);
        return $place;
    }
    if (!array_key_exists($key, $values)) { __doria_collection_missing($values, $key, $dictionary, $start, $end, $callable); }
    return $values[$key];
}

// Removes and returns the element at a key, or at a position of a list.
function __doria_collection_remove(array &$values, int|string $key, bool $dictionary, int $start, int $end, string $callable): mixed
{
    if (!array_key_exists($key, $values)) { __doria_collection_missing($values, $key, $dictionary, $start, $end, $callable); }
    $value = $values[$key];
    if ($dictionary) { unset($values[$key]); } else { array_splice($values, $key, 1); }
    return $value;
}

function __doria_collection_key_at(array $values, int $position): int|string
{
    return array_key_first(array_slice($values, $position, 1, true));
}

function __doria_collection_value_at(array $values, int $position): mixed
{
    return $values[__doria_collection_key_at($values, $position)];
}

function &__doria_collection_place_at(array &$values, int $position): mixed
{
    return $values[__doria_collection_key_at($values, $position)];
}

function __doria_collection_take_at(array &$values, int $position): mixed
{
    $key = __doria_collection_key_at($values, $position);
    $value = $values[$key];
    unset($values[$key]);
    return $value;
}

function __doria_collection_set_at(array &$values, int $position, mixed $replacement): void
{
    $key = __doria_collection_key_at($values, $position);
    $previous = $values[$key];
    $values[$key] = $replacement;
    __doria_drop_value($previous);
}

function __doria_dictionary_take(array &$values, int|string $key): mixed
{
    if (!array_key_exists($key, $values)) { return null; }
    $value = $values[$key];
    unset($values[$key]);
    return $value;
}

function __doria_collection_first(array|__DoriaOrderedCollection $values): mixed
{
    if (is_array($values)) { return $values === [] ? null : $values[array_key_first($values)]; }
    return count($values) === 0 ? null : $values->valueAt(0);
}

function __doria_collection_last(array|__DoriaOrderedCollection $values): mixed
{
    if (is_array($values)) { return $values === [] ? null : $values[array_key_last($values)]; }
    return count($values) === 0 ? null : $values->valueAt(count($values) - 1);
}

function __doria_collection_at(array|__DoriaOrderedCollection $values, int $position): mixed
{
    if ($position < 0 || $position >= count($values)) { return null; }
    return is_array($values) ? __doria_collection_value_at($values, $position) : $values->valueAt($position);
}

// Whether PHP can hold `count` more collection entries: each takes at
// least one 16-byte slot, within PHP's memory limit when it has one.
function __doria_collection_can_hold(int $count): bool
{
    $limit = trim((string) ini_get('memory_limit'));
    if ($limit === '' || $limit === '-1') { return $count <= intdiv(PHP_INT_MAX, 16); }
    $bytes = (int) $limit;
    $bytes = match (strtolower(substr($limit, -1))) {
        'g' => $bytes * 1073741824,
        'm' => $bytes * 1048576,
        'k' => $bytes * 1024,
        default => $bytes,
    };
    return $count <= intdiv(max(0, $bytes - memory_get_usage()), 16);
}

// A collection of `count` copies of `value`. A negative count panics, and
// so does a count PHP cannot allocate.
function __doria_collection_fill(mixed $value, int $count, int $start, int $end, string $callable): array
{
    if ($count < 0) { __doria_panic("P1311", $start, $end, null, $callable, ["count" => [1, $count]]); }
    if (!__doria_collection_can_hold($count)) { __doria_panic("P1313", $start, $end, null, $callable); }
    try {
        return array_fill(0, $count, $value);
    } catch (ValueError) {
        __doria_panic("P1313", $start, $end, null, $callable);
    }
}

// An empty collection with room reserved for `count` entries. PHP grows
// its storage itself, so only the checks remain.
function __doria_collection_capacity(array|__DoriaOrderedCollection $empty, int $count, int $start, int $end, string $callable): array|__DoriaOrderedCollection
{
    if ($count < 0) { __doria_panic("P1311", $start, $end, null, $callable, ["count" => [1, $count]]); }
    if (!__doria_collection_can_hold($count)) { __doria_panic("P1313", $start, $end, null, $callable); }
    return $empty;
}

function __doria_list_insert(array &$values, int $index, mixed $value, int $start, int $end, string $callable): void
{
    if ($index < 0 || $index > count($values)) {
        __doria_panic("P1310", $start, $end, null, $callable,
            ["index" => [1, $index], "length" => [2, count($values)]]);
    }
    array_splice($values, $index, 0, [$value]);
}

function __doria_set_add(array &$values, mixed $value): bool
{
    if (__doria_collection_index_of($values, $value) !== null) { return false; }
    $values[] = $value;
    return true;
}

function __doria_collection_contains(array|__DoriaOrderedCollection $values, mixed $value): bool
{
    return __doria_collection_index_of(is_array($values) ? $values : __doria_collection_values($values), $value) !== null;
}

function __doria_collection_clear(array &$values): void
{
    $previous = $values;
    $values = [];
    __doria_drop_value($previous);
}

/** @return list<array{0: mixed, 1: mixed}> */
function __doria_collection_pairs(array|__DoriaOrderedCollection $values): array
{
    if (!is_array($values)) { return $values->pairs(); }
    $pairs = [];
    foreach ($values as $key => $value) { $pairs[] = [$key, $value]; }
    return $pairs;
}

function __doria_collection_values(array|__DoriaOrderedCollection $values): array
{
    if (is_array($values)) { return array_values($values); }
    $result = [];
    foreach ($values->pairs() as [, $value]) { $result[] = $value; }
    return $result;
}

function __doria_collection_map(array $pairs): array
{
    $values = [];
    foreach ($pairs as [$key, $value]) { $values[$key] = $value; }
    return $values;
}

function __doria_set_union(array $left, array $right): array
{
    return __doria_primitive_set_from([...$left, ...$right]);
}

function __doria_set_intersect(array $left, array $right): array
{
    $result = [];
    foreach ($left as $value) {
        if (__doria_collection_index_of($right, $value) !== null) { $result[] = $value; }
    }
    return $result;
}

function __doria_set_difference(array $left, array $right): array
{
    $result = [];
    foreach ($left as $value) {
        if (__doria_collection_index_of($right, $value) === null) { $result[] = $value; }
    }
    return $result;
}
"#;
