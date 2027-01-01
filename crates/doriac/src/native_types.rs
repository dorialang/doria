//! How machine code tells types apart while a program runs.
//!
//! A `mixed` value, a class descriptor and a borrowed place each say which
//! type they hold, and code compares that with the types it expects. What is
//! written there follows from the type itself, never from where the program
//! declares it or what else it declares. So code stays as it is when a
//! declaration is added elsewhere, and two programs that use the same package
//! get the same code for it.

use crate::class_layout::ClassId;
use crate::enums::EnumId;
use crate::inline_value::InlineValueType;
use crate::mir;
use crate::native_abi::*;
use crate::native_closure_abi::{
    BorrowHomeIndex, BorrowHomeStorage, BORROW_HOME_BOXED_CLASS_KIND, BORROW_HOME_CLASS_KIND,
    BORROW_HOME_INTERFACE_KIND, BORROW_HOME_NOMINAL_ID_SHIFT,
};
use crate::numeric::{FloatType, IntegerType};
use crate::saved_results::declarations::Table;
use crate::saved_results::identity::{Identities, NUMBER_BITS};

/// The ancestors at these depths are found without asking how many there are.
const DIRECT_ANCESTORS: usize = 8;

/// The bytes of a word of a class's ancestry.
pub(crate) const ANCESTRY_WORD: usize = 4;

pub struct NativeTypes {
    pub(crate) identities: Identities,
    homes: BorrowHomeIndex,
}

/// The ancestry of what is no class.
pub(crate) const NO_ANCESTRY: [u32; DIRECT_ANCESTORS + 2] = {
    let mut words = [0; DIRECT_ANCESTORS + 2];
    words[0] = DIRECT_ANCESTORS as u32;
    words
};

/// Where the ancestry of a class that derives from another one names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AncestorPlace {
    /// At this word in every ancestry.
    Word(usize),
    /// At this word, or at the last one of an ancestry with fewer words,
    /// which names nothing.
    WordOrLast(usize),
}

/// The views of a concrete type as interfaces, as its descriptor holds them:
/// the shift and the mask, then the views. The view as an interface is at the
/// place that some bits of the number of the interface give: those that the
/// mask keeps after the shift. A place without a view is null.
pub(crate) struct InterfaceViews {
    pub(crate) shift: u32,
    pub(crate) mask: u32,
    pub(crate) places: Vec<Option<mir::InterfaceVtableId>>,
}

impl InterfaceViews {
    /// The bytes before the views: the shift and the mask, 32 bits each.
    pub(crate) const HEADER: usize = 8;

    pub(crate) fn header(&self) -> [u8; Self::HEADER] {
        let mut header = [0; Self::HEADER];
        header[..4].copy_from_slice(&self.shift.to_le_bytes());
        header[4..].copy_from_slice(&self.mask.to_le_bytes());
        header
    }
}

impl NativeTypes {
    pub fn new(program: &mir::Program) -> Self {
        Self::with_identities(program, Identities::new(program))
    }

    pub(crate) fn with_identities(program: &mir::Program, identities: Identities) -> Self {
        Self {
            identities,
            homes: BorrowHomeIndex::new(program),
        }
    }

    pub(crate) fn class(&self, id: ClassId) -> u32 {
        self.identities.number(Table::Classes, id.0)
    }

    pub fn interface(&self, id: mir::InterfaceTypeId) -> u32 {
        self.identities.number(Table::InterfaceTypes, id.0)
    }

    /// The name of the table in an object of the Cranelift backend.
    pub fn interface_vtable_symbol(&self, id: mir::InterfaceVtableId) -> String {
        let number = self.identities.number(Table::InterfaceVtables, id.0);
        format!("__doria_interface_vtable_{number}")
    }

    pub(crate) fn collection(&self, id: mir::CollectionTypeId) -> u32 {
        self.identities.number(Table::CollectionTypes, id.0)
    }

    pub(crate) fn enumeration(&self, id: EnumId) -> u32 {
        self.identities.number(Table::Enums, id.0)
    }

    pub(crate) fn closure(&self, id: mir::ClosureDescriptorId) -> u32 {
        self.identities.number(Table::ClosureDescriptors, id.0)
    }

    /// Those that no class declares have the numbers that no declaration has.
    fn inline_value(&self, ty: InlineValueType) -> u32 {
        match ty.nominal_class() {
            Some(class) => self.class(class),
            None => match ty {
                InlineValueType::Duration => 1,
                InlineValueType::Deadline => 2,
                _ => 3,
            },
        }
    }

    /// What the descriptor of a collection, or of its iterator, says instead
    /// of the number of a class.
    pub(crate) fn collection_descriptor(&self, id: mir::CollectionTypeId, iterator: bool) -> u64 {
        u64::MAX - (u64::from(self.collection(id)) * 2 + u64::from(iterator))
    }

    /// The tag of a `mixed` value and the number of its type.
    pub(crate) fn mixed_tag(&self, tag: mir::MixedTag) -> (u8, u32) {
        let number = |table, row| self.identities.number(table, row);
        match tag {
            mir::MixedTag::Bool => (MIXED_TAG_BOOL, 0),
            mir::MixedTag::Integer(IntegerType::Int8) => (MIXED_TAG_INT8, 0),
            mir::MixedTag::Integer(IntegerType::Int16) => (MIXED_TAG_INT16, 0),
            mir::MixedTag::Integer(IntegerType::Int32) => (MIXED_TAG_INT32, 0),
            mir::MixedTag::Integer(IntegerType::Int64) => (MIXED_TAG_INT64, 0),
            mir::MixedTag::Integer(IntegerType::UInt8) => (MIXED_TAG_UINT8, 0),
            mir::MixedTag::Integer(IntegerType::UInt16) => (MIXED_TAG_UINT16, 0),
            mir::MixedTag::Integer(IntegerType::UInt32) => (MIXED_TAG_UINT32, 0),
            mir::MixedTag::Integer(IntegerType::UInt64) => (MIXED_TAG_UINT64, 0),
            mir::MixedTag::Float(FloatType::Float32) => (MIXED_TAG_FLOAT32, 0),
            mir::MixedTag::Float(FloatType::Float64) => (MIXED_TAG_FLOAT64, 0),
            mir::MixedTag::String => (MIXED_TAG_STRING, 0),
            mir::MixedTag::Class(class) => (MIXED_TAG_CLASS, self.class(class)),
            mir::MixedTag::Interface(interface) => (MIXED_TAG_INTERFACE, self.interface(interface)),
            mir::MixedTag::Enum(id) => (MIXED_TAG_ENUM, self.enumeration(id)),
            mir::MixedTag::Inline(ty) => (MIXED_TAG_INLINE, self.inline_value(ty)),
            mir::MixedTag::PayloadEnum(ty) => (MIXED_TAG_PAYLOAD_ENUM, self.enumeration(ty.id)),
            mir::MixedTag::Function(ty) => (MIXED_TAG_FUNCTION, number(Table::FunctionTypes, ty.0)),
            mir::MixedTag::Pointer(ty) => (MIXED_TAG_POINTER, number(Table::PointerTypes, ty.0)),
            mir::MixedTag::Boundary(boundary) => (MIXED_TAG_BOUNDARY, boundary as u32),
            mir::MixedTag::ForeignAggregate(ty) => (
                MIXED_TAG_FOREIGN_AGGREGATE,
                number(Table::ForeignAggregates, ty.id.0),
            ),
        }
    }

    /// The enums with a payload, in an order that only they decide.
    pub(crate) fn payload_enums(&self, program: &mir::Program) -> Vec<mir::PayloadEnumType> {
        let enums = program.enums.iter();
        let mut enums = enums
            .filter_map(|definition| definition.payload_type())
            .collect::<Vec<_>>();
        enums.sort_by_key(|ty| self.enumeration(ty.id));
        enums
    }

    /// What a borrowed place says about the value of type `ty` it stores. Zero
    /// stands for a type whose places say nothing.
    pub(crate) fn borrow_home_key(&self, ty: mir::Type) -> u64 {
        let nominal =
            |number: u32, kind: u64| (u64::from(number) << BORROW_HOME_NOMINAL_ID_SHIFT) | kind;
        match ty {
            mir::Type::Class(id) | mir::Type::NullableClass(id) => {
                nominal(self.class(id), BORROW_HOME_CLASS_KIND)
            }
            mir::Type::Interface(id) | mir::Type::NullableInterface(id) => {
                nominal(self.interface(id), BORROW_HOME_INTERFACE_KIND)
            }
            mir::Type::Collection(id) | mir::Type::NullableCollection(id) => {
                nominal(self.collection(id), 3)
            }
            // Inline nullable carriers have a presence prefix. Their original
            // layout must stay distinct from the corresponding nonnullable slot.
            mir::Type::PayloadEnum(ty) => nominal(self.enumeration(ty.id), 4),
            mir::Type::NullablePayloadEnum(ty) => nominal(self.enumeration(ty.id), 5),
            mir::Type::Scalar(ty) => nominal(self.scalar_home(ty), 6),
            mir::Type::NullableScalar(ty) => nominal(self.scalar_home(ty), 7),
            mir::Type::String => 8,
            mir::Type::NullableString => 9,
            mir::Type::Region(kind) => {
                (u64::from(kind.is_writable()) << BORROW_HOME_NOMINAL_ID_SHIFT) | 11
            }
            mir::Type::NullableRegion(kind) => {
                (u64::from(kind.is_writable()) << BORROW_HOME_NOMINAL_ID_SHIFT) | 12
            }
            _ => 0,
        }
    }

    fn scalar_home(&self, ty: mir::ScalarType) -> u32 {
        match ty {
            mir::ScalarType::Integer(ty) => (ty as u32) << 2,
            mir::ScalarType::Float(ty) => ((ty as u32) << 2) | 1,
            mir::ScalarType::Bool => 2,
            mir::ScalarType::Enum(id) => (self.enumeration(id) << 2) | 2,
            mir::ScalarType::Inline(ty) => (self.inline_value(ty) << 2) | 3,
        }
    }

    pub(crate) fn storage_key(&self, storage: BorrowHomeStorage) -> u64 {
        match storage {
            BorrowHomeStorage::Value(ty) => self.borrow_home_key(ty),
            BorrowHomeStorage::BoxedClass(class) => {
                (u64::from(self.class(class)) << BORROW_HOME_NOMINAL_ID_SHIFT)
                    | BORROW_HOME_BOXED_CLASS_KIND
            }
            BorrowHomeStorage::NullableStringElement => 13,
        }
    }

    /// The types that a place which is read as `target` may store, in an order
    /// that only they decide.
    pub(crate) fn projection_types(
        &self,
        program: &mir::Program,
        target: mir::Type,
    ) -> Vec<mir::Type> {
        let mut types = self.homes.projection_types(program, target);
        types.sort_by_key(|ty| self.borrow_home_key(*ty));
        types
    }

    pub(crate) fn projection_storage(
        &self,
        program: &mir::Program,
        target: mir::Type,
    ) -> Vec<BorrowHomeStorage> {
        self.projection_types(program, target)
            .into_iter()
            .flat_map(BorrowHomeStorage::all_of)
            .collect()
    }

    /// The numbers of a class and its ancestors, as its descriptor holds them:
    /// a word that says how many follow, then each at its depth, and at the
    /// end a word that is zero.
    pub(crate) fn ancestry(&self, program: &mir::Program, class: ClassId) -> Vec<u32> {
        let mut words = (lineage(program, class).iter())
            .map(|class| self.class(*class))
            .collect::<Vec<_>>();
        words.reverse();
        words.resize(words.len().max(DIRECT_ANCESTORS), 0);
        words.insert(0, words.len() as u32);
        words.push(0);
        words
    }

    /// Where an ancestry names `class`, if it does.
    pub(crate) fn ancestor_place(&self, program: &mir::Program, class: ClassId) -> AncestorPlace {
        let depth = lineage(program, class).len() - 1;
        match depth < DIRECT_ANCESTORS {
            true => AncestorPlace::Word(depth + 1),
            false => AncestorPlace::WordOrLast(depth + 1),
        }
    }

    pub(crate) fn interface_views(&self, ty: mir::ImplementingType) -> InterfaceViews {
        let views = (self.homes.views_of(ty))
            .map(|(interface, view)| (self.interface(interface), view))
            .collect::<Vec<_>>();
        // Numbers differ, so at the latest all their bits tell them apart.
        let lengths = (0..=NUMBER_BITS).map(|bits| (bits, 1_usize << bits));
        for (bits, length) in lengths.filter(|(_, length)| *length >= views.len()) {
            let mask = length as u32 - 1;
            for shift in 0..=NUMBER_BITS - bits {
                let mut places = vec![None; length];
                let alone = (views.iter()).all(|(number, view)| {
                    let place = &mut places[(number >> shift & mask) as usize];
                    place.replace(*view).is_none()
                });
                if alone {
                    return InterfaceViews {
                        shift,
                        mask,
                        places,
                    };
                }
            }
        }
        unreachable!("two interfaces have the same number")
    }
}

/// `class` and its ancestors, the nearest first.
fn lineage(program: &mir::Program, class: ClassId) -> Vec<ClassId> {
    // A program that is not valid could have a class derive from itself.
    std::iter::successors(Some(class), |class| program.classes.get(class.0)?.parent)
        .take(program.classes.len())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrow_home_keys_preserve_storage_identity_across_nullable_views() {
        let source = r#"
interface Named { function name(): string; }
class First implements Named { function name(): string { return "first"; } }
class Second {}
enum Mood { case Happy; case Calm(int $since); }
function main(): void { List<int> $numbers = [1]; let $mood = Mood::Happy; let $first = new First(); let $second = new Second(); }
"#;
        let program = crate::lower_source_to_mir("homes.doria", source).unwrap();
        let types = &NativeTypes::new(&program);
        let key = |ty| types.borrow_home_key(ty);
        let class = crate::class_layout::ClassId(0);
        let interface = mir::InterfaceTypeId(0);
        let collection = mir::CollectionTypeId(0);
        assert_eq!(
            key(mir::Type::Class(class)),
            key(mir::Type::NullableClass(class))
        );
        assert_eq!(
            key(mir::Type::Interface(interface)),
            key(mir::Type::NullableInterface(interface))
        );
        assert_eq!(
            key(mir::Type::Collection(collection)),
            key(mir::Type::NullableCollection(collection))
        );
        let payload_enum = mir::PayloadEnumType {
            id: crate::enums::EnumId(0),
            capabilities: crate::enums::EnumCapabilities {
                copy: false,
                trivial_copy: false,
                needs_drop: true,
                equality: false,
            },
            size: 16,
            align: 8,
            nullable_size: 24,
            nullable_payload_offset: 8,
        };
        let keys = [
            key(mir::Type::Class(class)),
            types.storage_key(BorrowHomeStorage::BoxedClass(class)),
            types.storage_key(BorrowHomeStorage::BoxedClass(crate::class_layout::ClassId(
                1,
            ))),
            key(mir::Type::Interface(interface)),
            key(mir::Type::Collection(collection)),
            key(mir::Type::Class(crate::class_layout::ClassId(1))),
            key(mir::Type::PayloadEnum(payload_enum)),
            key(mir::Type::NullablePayloadEnum(payload_enum)),
            key(mir::Type::String),
            key(mir::Type::NullableString),
            key(mir::Type::Region(mir::RegionType::bytes(
                crate::types::ByteRegionKind::Readonly,
            ))),
            key(mir::Type::NullableRegion(mir::RegionType::bytes(
                crate::types::ByteRegionKind::Readonly,
            ))),
            key(mir::Type::Region(mir::RegionType::bytes(
                crate::types::ByteRegionKind::Writable,
            ))),
            key(mir::Type::NullableRegion(mir::RegionType::bytes(
                crate::types::ByteRegionKind::Writable,
            ))),
            key(mir::Type::Scalar(mir::ScalarType::Bool)),
            key(mir::Type::NullableScalar(mir::ScalarType::Bool)),
            key(mir::Type::Scalar(mir::ScalarType::Integer(
                crate::numeric::IntegerType::Int64,
            ))),
            key(mir::Type::NullableScalar(mir::ScalarType::Integer(
                crate::numeric::IntegerType::Int64,
            ))),
            key(mir::Type::Scalar(mir::ScalarType::Float(
                crate::numeric::FloatType::Float64,
            ))),
            key(mir::Type::NullableScalar(mir::ScalarType::Float(
                crate::numeric::FloatType::Float64,
            ))),
            key(mir::Type::Scalar(mir::ScalarType::Enum(
                crate::enums::EnumId(0),
            ))),
        ];
        for (index, key) in keys.iter().enumerate() {
            assert_ne!(*key, 0);
            assert!(!keys[index + 1..].contains(key));
        }
    }

    #[test]
    fn a_descriptor_names_all_ancestors_and_views_and_no_others() {
        let interfaces =
            (0..40).map(|index| format!("interface I{index} {{ function f{index}(): int; }}\n"));
        let classes = (0..12).map(|depth| {
            let parent = match depth {
                0 => "implements I0, I1, I2".to_string(),
                _ => format!("extends C{} implements I{}", depth - 1, depth + 2),
            };
            let first = if depth == 0 { 0 } else { depth + 2 };
            let methods = (first..depth + 3)
                .map(|index| format!("function f{index}(): int {{ return {index}; }}"))
                .collect::<String>();
            format!("open class C{depth} {parent} {{ {methods} }}\n")
        });
        let uses = (0..40).map(|index| {
            format!("function u{index}(I{index} $value): int {{ return $value->f{index}(); }}\n")
        });
        let source = interfaces.chain(classes).chain(uses).collect::<String>()
            + "function main(): void { let $last = new C11(); echo u13($last); }\n";
        let program = crate::lower_source_to_mir("ancestry.doria", source).unwrap();
        let types = NativeTypes::new(&program);
        for class in &program.classes {
            let words = types.ancestry(&program, class.id);
            for target in &program.classes {
                let word = match types.ancestor_place(&program, target.id) {
                    AncestorPlace::Word(word) => word,
                    AncestorPlace::WordOrLast(word) => word.min(words[0] as usize + 1),
                };
                let derives = class.id == target.id || class.ancestors.contains(&target.id);
                assert_eq!(words[word] == types.class(target.id), derives);
            }
            let implementing = mir::ImplementingType::Class(class.id);
            let views = types.interface_views(implementing);
            for interface in &program.interface_types {
                let place = (types.interface(interface.id) >> views.shift) & views.mask;
                let found = views.places[place as usize]
                    .filter(|view| program.interface_vtables[view.0].interface == interface.id);
                let view = program.interface_vtable(implementing, interface.id);
                assert_eq!(found, view, "{}", class.name);
            }
        }
    }
}
