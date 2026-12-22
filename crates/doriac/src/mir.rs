//! Unstable native-oriented MIR.
//!
//! MIR is the compiler-internal, backend-independent representation that Stage
//! 11 grows into the debug/interpreter oracle and future native lowering input.
//! The text dump is deterministic but not a stable public format.

pub mod companion;
pub mod escape;
pub mod local_access;
pub(crate) mod return_adaptation;
pub mod structure;
pub(crate) mod value_factory;

use std::{borrow::Cow, fmt};

pub use structure::{
    StructureCondition, StructureConstruct, StructureExit, StructureId, StructureOperation,
    StructureOrigin, StructurePlan, StructureShape,
};

use crate::build_plan::{SourceOrigin, SourceScope, TargetKind};
use crate::class_layout::{ClassId, ClassLayout, PropertyId};
use crate::enums::{
    EnumBackingType, EnumBackingValue, EnumCapabilities, EnumCaseId, EnumId, EnumLayout, EnumValue,
};
use crate::format_string::FormatPiece;
use crate::names::{PackageIdentity, SourceIdentity};
use crate::numeric::{FloatType, FloatValue, IntegerType, IntegerValue};
use crate::source::{SourceFile, SourceId, Span};
pub use crate::symbols::ReceiverMode;
use crate::symbols::{BindingId, ClosureId};
pub use crate::types::{ByteRegionKind, RetainedLifetime, ReturnBorrowKind};

#[derive(
    Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord,
)]
pub struct FunctionId(pub usize);

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockId(pub usize);

#[derive(
    Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord,
)]
pub struct LocalId(pub usize);

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StaticId(pub usize);

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConstantId(pub usize);

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CollectionTypeId(pub usize);

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FinalizerRegionId(pub usize);

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ErrorDescriptorId(pub usize);

/// An invariant, fully substituted interface specialization. Error occupies
/// the first identity so checked outcomes use the ordinary interface carrier.
#[derive(
    Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
pub struct InterfaceTypeId(pub usize);

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InterfaceVtableId(pub usize);

/// Concrete payload identity is independent of the interface view. Collection
/// identities are reserved for compiler-known implementers, not fake classes.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImplementingType {
    Class(ClassId),
    Collection(CollectionTypeId),
    /// Private cursor state: a borrowed collection pointer and a position.
    CollectionIterator(CollectionTypeId),
}

impl InterfaceTypeId {
    pub const ERROR: Self = Self(0);
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ErrorOriginId(pub usize);

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FunctionTypeId(pub usize);

/// The exact checked type of a data or C function pointer (Decision 0148
/// sections 3 and 12), which a `mixed` box records so that `is` tests the
/// access and pointee, or the C signature, exactly.
#[derive(
    Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord,
)]
pub struct PointerTypeId(pub usize);

/// A pointer type of the program, interned by its canonical checked type.
/// MIR carries no pointee: every pointer value is one address word, and the
/// identity exists only for exact `mixed` tags.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct PointerType {
    pub id: PointerTypeId,
    /// The canonical Doria spelling, such as `WritablePointer<int32>`.
    pub name: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClosureDescriptorId(pub usize);

#[derive(
    Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
pub struct ClosureEnvironmentLayoutId(pub usize);

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClosureEnvironmentFieldId(pub usize);

/// Source facts that PHP output writes the way the source reads them
/// (Decision 0148, amendment "Readable Facts In MIR"). Execution never
/// depends on them: every backend runs the same program without them.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Default, PartialEq, Eq)]
pub struct ReadableFacts {
    /// The calls the source writes `parent::method(...)`.
    pub parent_calls: std::collections::BTreeSet<Span>,
    /// Each callable's declared parameter defaults, by declared parameter
    /// (the receiver excluded). Every call passes every argument, so a
    /// default only documents the signature.
    pub parameter_defaults: std::collections::BTreeMap<FunctionId, Vec<Option<StaticValue>>>,
    /// The constructors of classes whose source declares none.
    pub implicit_constructors: std::collections::BTreeSet<FunctionId>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
pub struct Program {
    pub sources: Vec<SourceUnit>,
    pub packages: Vec<PackageUnit>,
    pub selected_target: SelectedTarget,
    pub source: SourceFile,
    pub compilation_context: crate::names::CompilationContext,
    pub namespace: Option<String>,
    pub global_symbols: crate::names::GlobalSymbolFacts,
    pub classes: Vec<Class>,
    pub enums: Vec<EnumDefinition>,
    pub collection_types: Vec<CollectionType>,
    pub interface_types: Vec<InterfaceType>,
    pub interface_vtables: Vec<InterfaceVtable>,
    pub statics: Vec<StaticProperty>,
    /// Every constant declaration, by `ConstantId`.
    pub constants: Vec<Constant>,
    pub error_descriptors: Vec<ErrorDescriptor>,
    pub error_origins: Vec<ErrorOrigin>,
    pub function_types: Vec<FunctionType>,
    pub closure_descriptors: Vec<ClosureDescriptor>,
    pub closure_environment_layouts: Vec<ClosureEnvironmentLayout>,
    pub foreign_aggregates: Vec<ForeignAggregateDefinition>,
    /// Every pointer type a `mixed` tag names, by `PointerTypeId`.
    pub pointer_types: Vec<PointerType>,
    /// The C-callable Doria functions (Decision 0148 section 12). Each has a C
    /// entry under the target's C convention, which checks the calling
    /// thread, links the Call Path to the outbound foreign call in
    /// progress (section 13) and calls the function as Doria code does.
    pub c_entries: Vec<FunctionId>,
    /// The native companion library the interpreter and PHP output run the
    /// program's unsafe regions in (Decision 0148 sections 22 and 23).
    /// Empty for a program without regions.
    pub companion: Companion,
    /// Source facts PHP output writes the way the source reads them.
    pub readable: ReadableFacts,
    /// Whether the program's own code holds a value whose storage the native
    /// runtime owns, or reads the monotonic clock for a deadline. Compiler-
    /// owned declarations are always reachable, so the classes above cannot
    /// say this; PHP output loads the runtime only when it is true.
    pub holds_native_storage: bool,
    /// Whether the program's own code operates a standard device: it calls
    /// a member of one, or converts one to an interface or mixed value and
    /// dispatches a stream transfer through an interface. The devices'
    /// transfer methods are always reachable, so PHP output reads this to
    /// select the shared runtime's standard I/O.
    pub operates_standard_device: bool,
    /// Which byte regions and payload enum values never escape, and how
    /// calls pass them (`escape`). Computed once the program is lowered.
    pub escape: escape::EscapeFacts,
    pub functions: Vec<Function>,
    /// The validated process entry. Libraries deliberately have no entry.
    pub selected_entry: Option<FunctionId>,
    /// Compatibility view for existing single-source backend code. Graph-aware
    /// consumers use `selected_entry`.
    pub entry: FunctionId,
}

impl PartialEq for Program {
    fn eq(&self, other: &Self) -> bool {
        self.classes == other.classes
            && self.compilation_context == other.compilation_context
            && self.namespace == other.namespace
            && self.enums == other.enums
            && self.collection_types == other.collection_types
            && self.interface_types == other.interface_types
            && self.interface_vtables == other.interface_vtables
            && self.statics == other.statics
            && self.constants == other.constants
            && self.error_descriptors == other.error_descriptors
            && self.error_origins == other.error_origins
            && self.function_types == other.function_types
            && self.closure_descriptors == other.closure_descriptors
            && self.closure_environment_layouts == other.closure_environment_layouts
            && self.foreign_aggregates == other.foreign_aggregates
            && self.pointer_types == other.pointer_types
            && self.functions == other.functions
            && self.selected_entry == other.selected_entry
            && self.entry == other.entry
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct SourceUnit {
    pub id: SourceId,
    pub identity: SourceIdentity,
    pub package: PackageIdentity,
    pub display_path: String,
    pub scope: SourceScope,
    pub origin: SourceOrigin,
    pub generated_for: Option<crate::build_plan::GeneratedFor>,
    pub active: bool,
    pub source: SourceFile,
}

impl SourceUnit {
    pub fn standalone(path: impl Into<String>, text: impl Into<String>) -> Self {
        let path = path.into();
        Self {
            id: SourceId(0),
            identity: SourceIdentity(path.clone()),
            package: PackageIdentity::Standalone,
            display_path: path.clone(),
            scope: SourceScope::Main,
            origin: SourceOrigin::Entry,
            generated_for: None,
            active: true,
            source: SourceFile::with_id(SourceId(0), path, text),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct PackageUnit {
    pub identity: PackageIdentity,
    pub normal_dependencies: Vec<PackageIdentity>,
    pub development_dependencies: Vec<PackageIdentity>,
}

impl PackageUnit {
    pub fn standalone() -> Self {
        Self {
            identity: PackageIdentity::Standalone,
            normal_dependencies: Vec::new(),
            development_dependencies: Vec::new(),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct SelectedTarget {
    pub package: PackageIdentity,
    pub kind: TargetKind,
    pub entry_source: Option<SourceIdentity>,
}

impl SelectedTarget {
    pub fn standalone(path: impl Into<String>) -> Self {
        Self {
            package: PackageIdentity::Standalone,
            kind: TargetKind::Binary,
            entry_source: Some(SourceIdentity(path.into())),
        }
    }
}

/// How a handle holds its value (Decision 0148 section 11, amendment
/// Readable Names of 2026-11-20). A one-word value is its own handle. A
/// two-word carrier, an open class value (object and class descriptor) or
/// a shared reference to an interface (control block and interface view),
/// is boxed: the handle addresses one runtime allocation holding both words
/// (`native_abi::HANDLE_BOX_CREATE`), and `reclaim` frees it.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum HandleCarrier {
    Word,
    Boxed,
}

impl Program {
    /// How a handle holds a value of `ty`, or `None` when no handle holds
    /// one: handles hold class values and the strong claims of
    /// `SharedReference<T>` and `WritableSharedReference<T>`.
    pub fn handle_carrier(&self, ty: Type) -> Option<HandleCarrier> {
        if !ty.is_handle_value() {
            return None;
        }
        let two_words = match ty {
            Type::Class(class) => self
                .classes
                .get(class.0)
                .is_some_and(|definition| definition.is_open),
            _ => ty.shared_interface().is_some(),
        };
        Some(if two_words {
            HandleCarrier::Boxed
        } else {
            HandleCarrier::Word
        })
    }

    /// Whether the executable links foreign code: any foreign call,
    /// including one of the platform C runtime or of a C function pointer
    /// (Decision 0148 section 20).
    pub fn links_foreign_code(&self) -> bool {
        self.functions.iter().any(Function::calls_foreign_code)
    }

    pub fn source_by_id(&self, id: SourceId) -> Option<&SourceFile> {
        self.sources
            .iter()
            .find(|source| source.id == id)
            .map(|source| &source.source)
    }

    pub fn source_for_span(&self, span: Span) -> Option<&SourceFile> {
        self.source_by_id(span.source)
    }

    pub(crate) fn carries_retained_sources(&self, ty: Type) -> bool {
        self.carries_retained_sources_inner(ty, &mut crate::collections::HashSet::default())
    }

    fn carries_retained_sources_inner(
        &self,
        ty: Type,
        visited: &mut crate::collections::HashSet<Type>,
    ) -> bool {
        if !visited.insert(ty) {
            return false;
        }
        match ty {
            Type::Region(_)
            | Type::NullableRegion(_)
            | Type::Function(_)
            | Type::NullableFunction(_) => true,
            Type::PayloadEnum(payload) | Type::NullablePayloadEnum(payload) => {
                self.enums.get(payload.id.0).is_some_and(|definition| {
                    definition.cases.iter().any(|case| {
                        case.payload
                            .iter()
                            .any(|field| self.carries_retained_sources_inner(field.ty, visited))
                    })
                })
            }
            Type::Class(class) | Type::NullableClass(class) => {
                self.classes.get(class.0).is_some_and(|class| {
                    matches!(
                        class.runtime_payload,
                        Some(
                            RuntimeClassPayload::ReadinessSet
                                | RuntimeClassPayload::TransferPlan
                                | RuntimeClassPayload::TransferGroup
                        )
                    ) || class.properties.iter().any(|property| {
                        property.borrowed_source.is_some()
                            || self.carries_retained_sources_inner(property.ty, visited)
                    })
                })
            }
            Type::Collection(collection) | Type::NullableCollection(collection) => self
                .collection_types
                .get(collection.0)
                .is_some_and(|collection| {
                    collection
                        .key
                        .is_some_and(|key| self.carries_retained_sources_inner(key, visited))
                        || self.carries_retained_sources_inner(collection.value, visited)
                }),
            Type::Interface(interface) | Type::NullableInterface(interface) => {
                self.interface_types
                    .get(interface.0)
                    .is_some_and(|definition| {
                        definition.requirement_origins.iter().any(|origin| {
                            crate::compiler_known_contracts::IterationOperation::from_requirement(
                                *origin,
                            ) == Some(
                                crate::compiler_known_contracts::IterationOperation::HasCurrent,
                            )
                        })
                    })
                    || self.interface_vtables.iter().any(|table| {
                        table.interface == interface
                            && match table.implementing_type {
                                ImplementingType::Class(class) => {
                                    self.carries_retained_sources_inner(Type::Class(class), visited)
                                }
                                ImplementingType::CollectionIterator(_) => true,
                                ImplementingType::Collection(collection) => self
                                    .carries_retained_sources_inner(
                                        Type::Collection(collection),
                                        visited,
                                    ),
                            }
                    })
            }
            _ => false,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct EnumDefinition {
    pub id: EnumId,
    pub name: String,
    /// The declaration this enum applies; a generic enum's specialization
    /// also records its type arguments, as a class does.
    pub declaration_name: String,
    pub arguments: Vec<Type>,
    pub source_span: Span,
    pub backing_type: Option<EnumBackingType>,
    pub cases: Vec<EnumCaseDefinition>,
    pub capabilities: EnumCapabilities,
    pub layout: EnumLayout,
}

impl EnumDefinition {
    pub fn payload_type(&self) -> Option<PayloadEnumType> {
        self.cases
            .iter()
            .any(|case| !case.payload.is_empty())
            .then(|| {
                let nullable = crate::enums::nullable_inline_layout(self.layout.shape())
                    .expect("validated payload enum has finite nullable layout");
                PayloadEnumType {
                    id: self.id,
                    capabilities: self.capabilities,
                    size: self.layout.size,
                    align: self.layout.align,
                    nullable_size: nullable.size,
                    nullable_payload_offset: nullable.payload_offset,
                }
            })
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct EnumCaseDefinition {
    pub id: EnumCaseId,
    pub name: String,
    pub tag: u32,
    pub backing_value: Option<EnumBackingValue>,
    pub payload: Vec<EnumPayloadDefinition>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct EnumPayloadDefinition {
    pub name: String,
    pub ty: Type,
}

impl Eq for Program {}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CollectionKind {
    Bytes,
    /// `CString` or `Utf16String` (Decision 0148 section 9): one runtime
    /// buffer of NUL-terminated code units, the value being the buffer's
    /// address. It has no elements a program reads or iterates; its value
    /// type is the code unit, `uint8` or `uint16`.
    ForeignString(crate::foreign::ForeignStringEncoding),
    TypedArray,
    List,
    Dictionary,
    SortedDictionary,
    Set,
    SortedSet,
    PriorityQueue,
    Deque,
}

impl CollectionKind {
    pub const fn is_dictionary(self) -> bool {
        matches!(self, Self::Dictionary | Self::SortedDictionary)
    }

    pub const fn is_set(self) -> bool {
        matches!(self, Self::Set | Self::SortedSet)
    }

    pub const fn is_ordered(self) -> bool {
        matches!(
            self,
            Self::SortedDictionary | Self::SortedSet | Self::PriorityQueue
        )
    }

    pub const fn supports_foreach(self) -> bool {
        !matches!(
            self,
            Self::Bytes | Self::ForeignString(_) | Self::PriorityQueue
        )
    }

    pub const fn supports_writable_element_iteration(self) -> bool {
        matches!(
            self,
            Self::TypedArray | Self::List | Self::Dictionary | Self::SortedDictionary | Self::Deque
        )
    }
}

/// Backend-neutral ordering identity for collection kinds whose public
/// semantics depend on a total order. This prevents native backends from
/// guessing signedness or delegating string order to their host platform.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CollectionComparator {
    SignedInteger(u8),
    UnsignedInteger(u8),
    Bool,
    StringBytes,
    Core,
}

impl CollectionComparator {
    /// How a hashed or ordered collection compares elements of `ty`: by the
    /// value's bits for the primitives, and through the core value operations
    /// for classes, interfaces and Copy enums (Decision 0096). Lowering and
    /// validation both ask this one function.
    pub const fn for_element(ty: Type) -> Option<Self> {
        match ty {
            Type::Scalar(ScalarType::Integer(integer)) if integer.is_signed() => {
                Some(Self::SignedInteger(integer.bit_width() as u8))
            }
            Type::Scalar(ScalarType::Integer(integer)) => {
                Some(Self::UnsignedInteger(integer.bit_width() as u8))
            }
            Type::Scalar(ScalarType::Bool) => Some(Self::Bool),
            Type::String => Some(Self::StringBytes),
            Type::Class(_)
            | Type::Interface(_)
            | Type::Scalar(ScalarType::Enum(_))
            | Type::PayloadEnum(_) => Some(Self::Core),
            _ => None,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct CollectionType {
    pub id: CollectionTypeId,
    pub kind: CollectionKind,
    pub key: Option<Type>,
    pub value: Type,
    pub comparator: Option<CollectionComparator>,
}

impl CollectionType {
    pub fn access_key_type(&self, access: NullableCollectionAccess) -> Option<Type> {
        match access {
            NullableCollectionAccess::Get | NullableCollectionAccess::Remove => self.key,
            NullableCollectionAccess::Index
                if matches!(
                    self.kind,
                    CollectionKind::Dictionary | CollectionKind::SortedDictionary
                ) =>
            {
                self.key
            }
            _ => Some(Type::Scalar(ScalarType::Integer(IntegerType::Int64))),
        }
    }

    pub fn uses_core_operations(&self) -> bool {
        self.comparator == Some(CollectionComparator::Core)
            || (matches!(self.kind, CollectionKind::Dictionary | CollectionKind::Set)
                && matches!(
                    self.key.unwrap_or(self.value),
                    Type::Class(_) | Type::Interface(_)
                ))
    }

    pub fn uses_core_hash(&self) -> bool {
        self.uses_core_operations()
            && matches!(self.kind, CollectionKind::Dictionary | CollectionKind::Set)
    }
}

/// The compiler performs all user comparisons before these storage operations.
/// Operands are materialized locals so mutation cannot hide a call or transfer.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum CoreCollectionOperation {
    Insert {
        position: LocalId,
        key: Option<LocalId>,
        value: LocalId,
        hash: Option<LocalId>,
        /// Mutations identify stored effects; fresh construction has no member identity.
        storage_origin: Option<Span>,
    },
    Remove {
        position: LocalId,
        key: Option<LocalId>,
        value: LocalId,
    },
    Swap {
        left: LocalId,
        right: LocalId,
    },
    KeyAt {
        position: LocalId,
        target: LocalId,
    },
    ValueAt {
        position: LocalId,
        target: LocalId,
    },
    Exchange {
        position: LocalId,
        value: LocalId,
        previous: LocalId,
        storage_origin: Option<Span>,
    },
    HashNext {
        hash: LocalId,
        previous: LocalId,
        target: LocalId,
    },
    HashPosition {
        slot: LocalId,
        target: LocalId,
    },
    RequireKey {
        position: LocalId,
    },
}

impl CoreCollectionOperation {
    pub fn inputs(&self) -> Vec<LocalId> {
        match self {
            Self::Insert {
                position,
                key,
                value,
                hash,
                ..
            } => [Some(*position), *key, Some(*value), *hash]
                .into_iter()
                .flatten()
                .collect(),
            Self::Remove { position, .. }
            | Self::KeyAt { position, .. }
            | Self::ValueAt { position, .. }
            | Self::RequireKey { position } => vec![*position],
            Self::Exchange {
                position, value, ..
            } => vec![*position, *value],
            Self::Swap { left, right } => vec![*left, *right],
            Self::HashNext { hash, previous, .. } => vec![*hash, *previous],
            Self::HashPosition { slot, .. } => vec![*slot],
        }
    }

    pub fn outputs(&self) -> Vec<LocalId> {
        match self {
            Self::Remove { key, value, .. } => [*key, Some(*value)].into_iter().flatten().collect(),
            Self::KeyAt { target, .. }
            | Self::ValueAt { target, .. }
            | Self::HashNext { target, .. }
            | Self::HashPosition { target, .. } => vec![*target],
            Self::Exchange { previous, .. } => vec![*previous],
            _ => Vec::new(),
        }
    }

    pub fn transfers(&self) -> Vec<LocalId> {
        match self {
            Self::Insert { key, value, .. } => [*key, Some(*value)].into_iter().flatten().collect(),
            Self::Exchange { value, .. } => vec![*value],
            _ => Vec::new(),
        }
    }

    pub fn mutates(&self) -> bool {
        matches!(
            self,
            Self::Insert { .. } | Self::Remove { .. } | Self::Swap { .. } | Self::Exchange { .. }
        )
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct InterfaceType {
    pub id: InterfaceTypeId,
    pub name: String,
    /// The declared interface this type specializes, as the source names it.
    pub declaration_name: String,
    /// The type arguments of this specialization, empty for an interface
    /// declared without type parameters. With `declaration_name` they are
    /// the specialization's identity.
    pub arguments: Vec<Type>,
    pub ancestors: Vec<InterfaceTypeId>,
    /// Nominal requirements survive pruning of unreachable executable methods.
    pub requirement_origins: Vec<Span>,
    pub methods: Vec<InterfaceMethod>,
}

impl InterfaceType {
    pub fn stream_operation(
        &self,
        slot: usize,
    ) -> Option<crate::compiler_known_stream::StreamOperation> {
        self.methods
            .get(slot)?
            .requirement_origins
            .iter()
            .find_map(|origin| {
                crate::compiler_known_stream::StreamOperation::from_requirement(*origin)
            })
    }

    pub fn iteration_operation(
        &self,
        slot: usize,
    ) -> Option<crate::compiler_known_contracts::IterationOperation> {
        self.methods
            .get(slot)?
            .requirement_origins
            .iter()
            .find_map(|origin| {
                crate::compiler_known_contracts::IterationOperation::from_requirement(*origin)
            })
    }

    pub fn error() -> Self {
        Self {
            id: InterfaceTypeId::ERROR,
            name: "Error".into(),
            declaration_name: "Error".into(),
            arguments: Vec::new(),
            ancestors: Vec::new(),
            requirement_origins: Vec::new(),
            methods: Vec::new(),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct InterfaceMethod {
    /// Every checked declaration satisfied by this slot, including redeclared
    /// inherited contracts. Display names do not establish nominal capability.
    pub requirement_origins: Vec<Span>,
    pub name: String,
    pub arguments: Vec<Type>,
    pub signature: FunctionTypeId,
    pub receiver_mode: ReceiverMode,
    pub exact_dynamic_return: bool,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct InterfaceVtable {
    pub id: InterfaceVtableId,
    pub implementing_type: ImplementingType,
    pub interface: InterfaceTypeId,
    pub conformance_origin: Span,
    /// Same payload and ownership, with the ancestor's checked method view.
    pub ancestors: Vec<InterfaceVtableId>,
    pub methods: Vec<FunctionId>,
    /// Error reporting facts belong to the payload, not to another owner.
    pub error_descriptor: Option<ErrorDescriptorId>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum StreamCallbackTarget {
    /// A closed concrete receiver calls its existing entry directly.
    Static {
        vtable: InterfaceVtableId,
        entry: FunctionId,
    },
    /// Resolve the selected interface from the original class descriptor.
    ClassDescriptor,
    /// Use the original erased receiver's vtable, without changing its view.
    InterfaceDescriptor,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct StreamCallbackPlan {
    pub receiver: Type,
    pub operation: crate::compiler_known_stream::StreamOperation,
    pub interface: InterfaceTypeId,
    pub slot: usize,
    pub signature: FunctionTypeId,
    pub target: StreamCallbackTarget,
}

impl Program {
    /// Public diagnostics identify authored callables, not executable symbols.
    pub fn diagnostic_callable_name<'a>(&'a self, function: &'a Function) -> Cow<'a, str> {
        if let Some(closure) = &function.closure {
            Cow::Borrowed(&self.closure_descriptors[closure.descriptor.0].debug_identity)
        } else if let Some(method) = &function.method {
            let class = self
                .classes
                .iter()
                .find(|class| class.id == method.class)
                .expect("validated method class exists");
            Cow::Owned(format!("{}::{}", class.name, method.name))
        } else {
            Cow::Borrowed(&function.name)
        }
    }

    /// Select a callback from validated nominal conformance, retaining the
    /// registered static type and its ordinary dispatch metadata. This does not
    /// convert, copy, own or borrow a runtime receiver.
    pub fn stream_callback(
        &self,
        receiver: Type,
        operation: crate::compiler_known_stream::StreamOperation,
    ) -> Option<StreamCallbackPlan> {
        let slot_in = |interface: InterfaceTypeId| {
            let definition = self.interface_types.get(interface.0)?;
            definition
                .methods
                .iter()
                .enumerate()
                .find(|(slot, _)| definition.stream_operation(*slot) == Some(operation))
                .map(|(slot, method)| (slot, method.signature))
        };
        let concrete_receiver = match receiver {
            Type::Scalar(ScalarType::Inline(ty)) => {
                ty.nominal_class().map_or(receiver, Type::Class)
            }
            _ => receiver,
        };
        let (interface, slot, signature, target) = match concrete_receiver {
            Type::Class(class) => {
                let definition = self.classes.get(class.0)?;
                let (table, slot, signature) = self.interface_vtables.iter().find_map(|table| {
                    if table.implementing_type != ImplementingType::Class(class) {
                        return None;
                    }
                    let (slot, signature) = slot_in(table.interface)?;
                    Some((table, slot, signature))
                })?;
                let target = if definition.is_open {
                    StreamCallbackTarget::ClassDescriptor
                } else {
                    StreamCallbackTarget::Static {
                        vtable: table.id,
                        entry: *table.methods.get(slot)?,
                    }
                };
                (table.interface, slot, signature, target)
            }
            Type::Interface(interface) => {
                let (slot, signature) = slot_in(interface)?;
                (
                    interface,
                    slot,
                    signature,
                    StreamCallbackTarget::InterfaceDescriptor,
                )
            }
            _ => return None,
        };
        Some(StreamCallbackPlan {
            receiver,
            operation,
            interface,
            slot,
            signature,
            target,
        })
    }

    pub fn interface_vtable(
        &self,
        implementing_type: ImplementingType,
        interface: InterfaceTypeId,
    ) -> Option<InterfaceVtableId> {
        self.interface_vtables
            .iter()
            .find(|table| {
                table.implementing_type == implementing_type && table.interface == interface
            })
            .map(|table| table.id)
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct StaticProperty {
    pub id: StaticId,
    pub class: ClassId,
    pub name: String,
    /// Who may read the property; PHP output declares it with this access.
    pub access: crate::ast::MemberAccess,
    pub source_span: Span,
    pub ty: Type,
    pub writable: bool,
    pub initializer: StaticValue,
}

/// A constant declaration and its folded value. Code reads a constant as
/// that value, folded into the reading operand; the table keeps each
/// declaration for backends that also emit declarations: PHP output declares
/// a top-level constant as a PHP constant and a class constant in each PHP
/// class of its class's specializations.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct Constant {
    pub id: ConstantId,
    /// The class specialization that declares the constant; `None` for a
    /// top-level constant.
    pub class: Option<ClassId>,
    /// The global symbol of a top-level constant.
    pub symbol: Option<crate::names::GlobalSymbolId>,
    pub name: String,
    pub access: crate::ast::MemberAccess,
    pub source_span: Span,
    /// The declared type, or the type of the value for an undeclared one.
    /// A constant that declares no type and holds `null` has type `?mixed`:
    /// MIR has no type whose only value is `null`.
    pub ty: Type,
    pub value: StaticValue,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum StaticValue {
    Scalar(ScalarValue),
    String(String),
    Null,
    PayloadEnum(PayloadEnumConstant),
    ForeignAggregate(ForeignAggregateConstant),
}

/// A property default the source writes as a constant expression
/// (Decision 0148, Amendment: Readable Facts In MIR), kept as the source
/// writes it. Execution never reads it: the constructor phase initializes
/// the property with the expression's value. Output that declares property
/// defaults, such as PHP, declares the property with it.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum ConstantExpression {
    /// A literal or an enum case.
    Value(StaticValue),
    /// A read of a named constant.
    Constant(ConstantId),
    /// A list or keyed array literal.
    Array(Vec<ConstantArrayElement>),
    Grouped(Box<ConstantExpression>),
    Not(Box<ConstantExpression>),
    Binary {
        operator: ConstantOperator,
        left: Box<ConstantExpression>,
        right: Box<ConstantExpression>,
    },
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ConstantArrayElement {
    pub key: Option<ConstantExpression>,
    pub value: ConstantExpression,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum ConstantOperator {
    And,
    Or,
    Xor,
    Coalesce,
    Equal,
    NotEqual,
}

impl fmt::Display for ConstantExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value(value) => write!(formatter, "{value:?}"),
            Self::Constant(constant) => write!(formatter, "constant{}", constant.0),
            Self::Array(elements) => {
                write!(formatter, "[")?;
                for (index, element) in elements.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, ", ")?;
                    }
                    if let Some(key) = &element.key {
                        write!(formatter, "{key} => ")?;
                    }
                    write!(formatter, "{}", element.value)?;
                }
                write!(formatter, "]")
            }
            Self::Grouped(value) => write!(formatter, "({value})"),
            Self::Not(value) => write!(formatter, "!{value}"),
            Self::Binary {
                operator,
                left,
                right,
            } => write!(formatter, "({left} {operator:?} {right})"),
        }
    }
}

/// A foreign struct or union built from constant fields (Decision 0148
/// section 6): every byte zero, with each field's value stored at its
/// offset in the target's C layout. A union holds at most one field.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ForeignAggregateConstant {
    pub ty: ForeignAggregateType,
    pub fields: Vec<ForeignFieldConstant>,
}

/// One constant field: `value`, of the field's type `ty`, at `offset`
/// bytes from the start of the aggregate. `ty` is a scalar, a nullable
/// pointer, whose `null` is address zero, or a nested foreign struct or
/// union.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ForeignFieldConstant {
    pub offset: u64,
    pub ty: Type,
    pub value: StaticValue,
}

impl ForeignAggregateConstant {
    /// The aggregate's bytes on the target: zero, with each field's bytes
    /// in the target's byte order at its offset. Static data of the
    /// aggregate is exactly these bytes.
    pub fn bytes(&self) -> Vec<u8> {
        let mut bytes = vec![0; self.ty.size as usize];
        for (offset, value) in self.scalar_fields() {
            let data = value.data_bytes();
            let start = offset as usize;
            bytes[start..start + data.len()].copy_from_slice(&data);
        }
        bytes
    }

    /// The bytes of the value present in a `?Name` static: the presence
    /// byte 1 at offset 0 and [`Self::bytes`] at the payload offset, in the
    /// nullable inline layout of its type.
    pub fn nullable_bytes(&self) -> Vec<u8> {
        let mut bytes = vec![0; self.ty.nullable_size as usize];
        bytes[0] = 1;
        let start = self.ty.nullable_payload_offset as usize;
        bytes[start..start + self.ty.size as usize].copy_from_slice(&self.bytes());
        bytes
    }

    /// Each scalar field's bytes and absolute offset, nested aggregates
    /// included; a `null` pointer is zero and stores nothing.
    pub fn scalar_fields(&self) -> Vec<(u64, ScalarValue)> {
        let mut scalars = Vec::new();
        self.collect_scalars(0, &mut scalars);
        scalars
    }

    fn collect_scalars(&self, base: u64, scalars: &mut Vec<(u64, ScalarValue)>) {
        for field in &self.fields {
            match &field.value {
                StaticValue::Scalar(value) => scalars.push((base + field.offset, *value)),
                StaticValue::ForeignAggregate(nested) => {
                    nested.collect_scalars(base + field.offset, scalars)
                }
                StaticValue::Null | StaticValue::String(_) | StaticValue::PayloadEnum(_) => {}
            }
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct PayloadEnumConstant {
    pub ty: PayloadEnumType,
    pub case: EnumCaseId,
    pub fields: Vec<StaticValue>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct Class {
    pub id: ClassId,
    pub name: String,
    pub declaration_name: String,
    /// Concrete specialization identity; names are only display metadata.
    pub arguments: Vec<Type>,
    pub source_span: Span,
    pub is_open: bool,
    /// Whether reachable code constructs the class or a class derived from
    /// it (Decision 0148 section 17). An unconstructed class has no instance:
    /// no constructor or destructor is emitted for it.
    pub constructed: bool,
    /// Whether the class's interface implementations are emitted: reachable
    /// code constructs it or names it, or a class derived from it, as a type,
    /// and dispatches to their witnesses through a conformance.
    pub implementations_reached: bool,
    pub parent: Option<ClassId>,
    pub ancestors: Vec<ClassId>,
    pub virtual_methods: Vec<VirtualMethodSlot>,
    pub properties: Vec<Property>,
    pub layout: ClassLayout,
    /// Runtime-owned opaque storage has no source-visible property layout.
    pub runtime_payload: Option<RuntimeClassPayload>,
    pub constructor: Option<FunctionId>,
    pub destructor: Option<FunctionId>,
    pub error_descriptor: Option<ErrorDescriptorId>,
    pub error_origin_offset: Option<u32>,
}

impl Class {
    pub fn inline_copy_type(&self) -> Option<crate::inline_value::InlineValueType> {
        crate::inline_value::InlineValueKind::for_name(&self.declaration_name)
            .map(|kind| kind.specialize(self.id))
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeClassPayload {
    OwnedFile,
    ReadinessSet,
    TransferPlan,
    TransferGroup,
    CancellationSource,
    /// A spawned `Child`: its handle, pipes, cleanup policy and cached exit
    /// status. Dropping it closes the pipes, then applies the policy once.
    ChildProcess,
}

impl RuntimeClassPayload {
    pub fn for_declaration(name: &str, source: crate::source::SourceId) -> Option<Self> {
        if source == crate::compiler_known_concurrency::SOURCE_ID
            && name == crate::compiler_known_concurrency::CANCELLATION_SOURCE
        {
            return Some(Self::CancellationSource);
        }
        if source != crate::compiler_known_stream::SOURCE_ID {
            return None;
        }
        if crate::compiler_known_stream::owns_native_file(name) {
            Some(Self::OwnedFile)
        } else if name == crate::compiler_known_stream::READINESS_SET {
            Some(Self::ReadinessSet)
        } else if name == crate::compiler_known_stream::TRANSFER_PLAN {
            Some(Self::TransferPlan)
        } else if name == crate::compiler_known_stream::TRANSFER_GROUP {
            Some(Self::TransferGroup)
        } else if name == crate::compiler_known_stream::CHILD {
            Some(Self::ChildProcess)
        } else {
            None
        }
    }

    /// A runtime factory owns allocation and initialization of opaque storage.
    pub const fn constructor_factory(self) -> Option<&'static str> {
        match self {
            Self::CancellationSource => Some(crate::native_abi::CANCELLATION_NEW),
            Self::OwnedFile
            | Self::ReadinessSet
            | Self::TransferPlan
            | Self::TransferGroup
            | Self::ChildProcess => None,
        }
    }

    pub const fn drop_entry_point(self) -> &'static str {
        match self {
            Self::OwnedFile => "dr_v1_file_object_drop",
            Self::ReadinessSet => "dr_v1_readiness_set_drop",
            Self::TransferPlan => "dr_v1_transfer_plan_drop",
            Self::TransferGroup => "dr_v1_transfer_adapter_group_drop",
            Self::CancellationSource => crate::native_abi::CANCELLATION_RELEASE,
            Self::ChildProcess => "dr_v1_child_process_drop",
        }
    }

    pub const fn drop_deallocates(self) -> bool {
        matches!(
            self,
            Self::ReadinessSet
                | Self::TransferPlan
                | Self::TransferGroup
                | Self::CancellationSource
                | Self::ChildProcess
        )
    }

    pub const fn drop_uses_frame(self) -> bool {
        !matches!(self, Self::TransferPlan | Self::CancellationSource)
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ErrorDescriptor {
    pub id: ErrorDescriptorId,
    pub class: ClassId,
    pub type_name: String,
    pub message_property: PropertyId,
    pub assertion: Option<AssertionErrorDescriptor>,
    pub io_transferred_byte_count_property: Option<PropertyId>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct AssertionErrorDescriptor {
    pub fact_properties: [PropertyId; 12],
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ErrorOrigin {
    pub id: ErrorOriginId,
    pub span: Span,
    pub callable: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckedEffect {
    Concrete(ErrorDescriptorId),
    Interface(InterfaceTypeId),
    Any,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct Property {
    pub id: PropertyId,
    pub name: String,
    pub ty: Type,
    pub writable: bool,
    pub promoted: bool,
    pub borrowed_source: Option<crate::types::RetainedFieldAccess>,
    /// Who may name the property. The checker enforces it; output that
    /// other code reads, such as PHP, declares it.
    pub access: crate::ast::MemberAccess,
    /// Whether an ancestor declares the property. A class's layout lists
    /// every property it stores; its own declaration lists the rest.
    pub inherited: bool,
}

impl Property {
    pub(crate) fn stores_retained_place(&self) -> bool {
        self.borrowed_source
            .is_some_and(crate::types::RetainedFieldAccess::is_writable)
    }

    pub fn permits_write_through(&self) -> bool {
        crate::types::RetainedFieldAccess::permits_write_through(
            self.borrowed_source,
            self.writable,
        )
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticFrame {
    Authored,
    /// A dispatch adapter forwards to this authored implementation.
    Forwarded(FunctionId),
    /// A compiler-known function, or a compiler-owned collection entry,
    /// executes at the caller's site.
    Caller,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
pub struct Function {
    pub id: FunctionId,
    pub name: String,
    pub source_span: Span,
    pub diagnostic_frame: DiagnosticFrame,
    pub method: Option<MethodIdentity>,
    /// The callable's own type arguments, in declaration order. A class's
    /// type arguments belong to its class; a function or method that
    /// declares none has none.
    pub type_arguments: Vec<Type>,
    pub virtual_slot: Option<u32>,
    pub receiver_mode: Option<ReceiverMode>,
    pub closure: Option<ClosureFunction>,
    pub params: Vec<LocalId>,
    pub parameter_modes: Vec<FunctionParameterMode>,
    pub return_type: ReturnType,
    pub return_borrow: Option<ReturnBorrow>,
    pub required_checked_effects: Vec<CheckedEffect>,
    pub ambient_checked_effects: Vec<CheckedEffect>,
    pub test_assertion_checked_effects: Vec<CheckedEffect>,
    /// Complete runtime profile: required union ambient union test assertion.
    pub checked_effects: Vec<CheckedEffect>,
    pub locals: Vec<Local>,
    pub blocks: Vec<BasicBlock>,
    pub entry_block: BlockId,
    /// The function's unsafe regions in source order (Decision 0148
    /// sections 22 and 23).
    pub unsafe_regions: Vec<UnsafeRegion>,
    /// How the blocks nest into source control flow, for backends that emit
    /// structured code.
    pub structure: StructurePlan,
}

impl PartialEq for Function {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.name == other.name
            && self.diagnostic_frame == other.diagnostic_frame
            && self.method == other.method
            && self.type_arguments == other.type_arguments
            && self.virtual_slot == other.virtual_slot
            && self.receiver_mode == other.receiver_mode
            && self.closure == other.closure
            && self.params == other.params
            && self.parameter_modes == other.parameter_modes
            && self.return_type == other.return_type
            && self.return_borrow == other.return_borrow
            && self.required_checked_effects == other.required_checked_effects
            && self.ambient_checked_effects == other.ambient_checked_effects
            && self.test_assertion_checked_effects == other.test_assertion_checked_effects
            && self.checked_effects == other.checked_effects
            && self.locals == other.locals
            && self.blocks == other.blocks
            && self.entry_block == other.entry_block
            && self.unsafe_regions == other.unsafe_regions
            && self.structure == other.structure
    }
}

impl Function {
    pub(crate) fn retained_sources_plan(&self) -> Option<&RetainedSourcesPlan> {
        self.blocks
            .get(self.entry_block.0)?
            .statements
            .iter()
            .find_map(|statement| match statement {
                Statement::ControlFlowPlan(ControlFlowPlan::RetainedSources(plan)) => Some(plan),
                _ => None,
            })
    }

    pub(crate) fn retains_writable_input(&self, local: LocalId) -> bool {
        self.retained_sources_plan().is_some_and(|plan| {
            plan.constructs
                .iter()
                .any(|source| source.local == local && !source.inherited && source.writable)
        })
    }

    /// Whether writes to a parameter go to the caller's place through its
    /// borrow home: a retained writable constructor input, and a writable
    /// Copy parameter of a function or method. A closure receives such a
    /// parameter's address directly, and a move-owned value is changed
    /// through the value it already shares.
    pub fn writes_through_parameter_home(&self, local: LocalId) -> bool {
        self.promotes_writable_input(local)
            || self.closure.is_none()
                && self
                    .params
                    .iter()
                    .position(|parameter| *parameter == local)
                    .is_some_and(|index| {
                        (index > 0 || self.receiver_mode.is_none())
                            && self.parameter_modes.get(index)
                                == Some(&FunctionParameterMode::Writable)
                            && self
                                .locals
                                .get(local.0)
                                .is_some_and(|definition| !definition.ty.has_move_ownership())
                    })
    }

    pub(crate) fn promotes_writable_input(&self, local: LocalId) -> bool {
        self.retains_writable_input(local)
            && self
                .retained_sources_plan()
                .is_some_and(|plan| plan.promotions.iter().any(|(_, input)| *input == local))
    }

    pub fn has_checked_transport(&self) -> bool {
        self.method
            .as_ref()
            .and_then(|method| method.virtual_family.as_ref())
            .map_or(!self.checked_effects.is_empty(), |family| {
                family.checked_transport
            })
    }

    pub fn owns_diagnostic_frame(&self) -> bool {
        self.diagnostic_frame == DiagnosticFrame::Authored
    }

    /// Whether this is an extern declaration's function, whose body is its
    /// foreign call of the declaration's symbol (Decision 0148 section 15).
    pub fn is_foreign_binding(&self) -> bool {
        self.foreign_calls()
            .any(|function| matches!(function.callee, ForeignCallee::Symbol { .. }))
    }

    /// Whether this function calls into C: an extern declaration's body,
    /// or a call of a C function pointer value (section 12).
    pub fn calls_foreign_code(&self) -> bool {
        self.foreign_calls().next().is_some()
    }

    fn foreign_calls(&self) -> impl Iterator<Item = &ForeignFunction> {
        self.blocks.iter().flat_map(|block| {
            block
                .statements
                .iter()
                .filter_map(|statement| match statement {
                    Statement::ForeignCall { function, .. } => Some(function.as_ref()),
                    _ => None,
                })
        })
    }

    pub fn uses_virtual_receiver_abi(&self) -> bool {
        self.virtual_slot.is_some() && self.receiver_mode.is_some()
    }

    /// Replacing an exclusive borrowed place destroys its previous value, but
    /// does not give this frame ownership of the replacement.
    pub fn is_writable_borrowed_place(&self, local: LocalId) -> bool {
        self.params
            .iter()
            .position(|parameter| *parameter == local)
            .is_some_and(|index| {
                // A writable parameter of any type lends the caller's place
                // (Andrew's ruling of 2026-11-21, "Writable always borrows").
                self.parameter_modes.get(index) == Some(&FunctionParameterMode::Writable)
                    && (self.closure.is_some()
                        || self.promotes_writable_input(local)
                        || index > 0
                        || self.receiver_mode.is_none())
            })
            || self.closure.as_ref().is_some_and(|closure| {
                closure
                    .capture_locals
                    .iter()
                    .any(|(_, capture)| *capture == local)
                    && self
                        .locals
                        .get(local.0)
                        .is_some_and(|definition| definition.writable && !definition.owned)
            })
    }
}

impl Eq for Function {}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FunctionInvocationMode {
    Readonly,
    Writable,
    Once,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FunctionParameterMode {
    Readonly,
    Writable,
    Take,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq, Hash)]
pub struct FunctionParameter {
    pub mode: FunctionParameterMode,
    pub ty: Type,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq, Hash)]
pub struct FunctionType {
    pub id: FunctionTypeId,
    pub invocation_mode: FunctionInvocationMode,
    pub parameters: Vec<FunctionParameter>,
    pub return_type: ReturnType,
    /// Structural source identity contains required effects only.
    pub checked_effects: Vec<CheckedEffect>,
    /// Uniform runtime capability for the two canonical ambient I/O Errors.
    pub ambient_checked_effects: Vec<CheckedEffect>,
    /// Test-only execution capability, excluded from authored structural identity.
    pub test_assertion_checked_effects: Vec<CheckedEffect>,
    pub return_borrow: Option<ReturnBorrow>,
}

impl FunctionType {
    pub fn has_checked_transport(&self) -> bool {
        !self.checked_effects.is_empty()
            || !self.ambient_checked_effects.is_empty()
            || !self.test_assertion_checked_effects.is_empty()
    }

    pub fn complete_checked_effects(&self) -> Vec<CheckedEffect> {
        let mut complete = self.checked_effects.clone();
        for effect in &self.ambient_checked_effects {
            if !complete.contains(effect) {
                complete.push(*effect);
            }
        }
        for effect in &self.test_assertion_checked_effects {
            if !complete.contains(effect) {
                complete.push(*effect);
            }
        }
        complete
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ClosureDescriptor {
    pub id: ClosureDescriptorId,
    pub source_closure: ClosureId,
    pub source_instance: ClosureOwner,
    pub function_type: FunctionTypeId,
    pub entry_function: FunctionId,
    pub environment_layout: Option<ClosureEnvironmentLayoutId>,
    pub environment_placement: ClosureEnvironmentPlacement,
    pub invocation_mode: FunctionInvocationMode,
    pub source_span: Span,
    pub debug_identity: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClosureOwner {
    Callable(FunctionId),
    PropertyInitializer(PropertyId),
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClosureEnvironmentPlacement {
    None,
    Stack,
    Heap,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClosureEnvironmentStorage {
    ReadonlyBorrow,
    WritableBorrow,
    Owned,
}

impl ClosureEnvironmentStorage {
    /// Environment ownership and invocation access are separate: a repeatable
    /// call borrows an owned capture; only a consuming call transfers it.
    pub fn invocation_binding(self, invocation_mode: FunctionInvocationMode) -> Self {
        match (self, invocation_mode) {
            (Self::Owned, FunctionInvocationMode::Readonly) => Self::ReadonlyBorrow,
            (Self::Owned, FunctionInvocationMode::Writable) => Self::WritableBorrow,
            _ => self,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClosureCaptureAcquisition {
    ReadonlyBorrow,
    WritableBorrow,
    Copy,
    Move,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ClosureEnvironmentField {
    pub id: ClosureEnvironmentFieldId,
    pub logical_index: usize,
    pub physical_index: usize,
    pub ty: Type,
    pub storage: ClosureEnvironmentStorage,
    pub source_binding: BindingId,
    pub environment_binding: BindingId,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ClosureEnvironmentLayout {
    pub id: ClosureEnvironmentLayoutId,
    pub fields: Vec<ClosureEnvironmentField>,
    pub logical_release_order: Vec<usize>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ClosureFunction {
    pub descriptor: ClosureDescriptorId,
    pub function_type: FunctionTypeId,
    pub environment_layout: Option<ClosureEnvironmentLayoutId>,
    pub hidden_environment: LocalId,
    pub capture_locals: Vec<(ClosureEnvironmentFieldId, LocalId)>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct MethodIdentity {
    pub class: ClassId,
    pub name: String,
    /// Who may call the method, as the class declares it.
    pub access: crate::ast::MemberAccess,
    /// On the entry a call uses when it knows the receiver's exact class:
    /// the virtual method whose body this entry runs without dispatch.
    pub direct_entry_of: Option<FunctionId>,
    pub return_adapter: Option<VirtualReturnAdapter>,
    pub virtual_family: Option<VirtualMethodFamily>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct VirtualReturnAdapter {
    pub implementation: FunctionId,
    pub direct: FunctionId,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq, Hash)]
pub struct VirtualMethodFamily {
    pub declaration: Span,
    pub owner: ClassId,
    pub arguments: Vec<Type>,
    pub return_type: ReturnType,
    pub return_borrow: Option<ReturnBorrow>,
    pub receiver_mode: ReceiverMode,
    /// Physical status/result transport survives logical error narrowing.
    pub checked_transport: bool,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct VirtualMethodSlot {
    pub family: VirtualMethodFamily,
    /// The selected declaration's contract survives inactive body admission.
    pub receiver_mode: ReceiverMode,
    pub return_type: ReturnType,
    pub return_borrow: Option<ReturnBorrow>,
    pub implementation: Option<FunctionId>,
}

impl ReceiverMode {
    pub fn parameter_mode(self) -> FunctionParameterMode {
        match self {
            Self::Readonly => FunctionParameterMode::Readonly,
            Self::Writable => FunctionParameterMode::Writable,
            Self::Consuming => FunctionParameterMode::Take,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReturnBorrow {
    pub source: BorrowSource,
    pub writable: bool,
    pub kind: ReturnBorrowKind,
    pub lifetime: RetainedLifetime,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BorrowSource {
    Receiver,
    Parameter(usize),
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReturnType {
    Value(Type),
    Void,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScalarType {
    Integer(IntegerType),
    Float(FloatType),
    Bool,
    /// A nominal unit/backed enum whose physical tag width is backend-private.
    Enum(EnumId),
    Inline(crate::inline_value::InlineValueType),
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScalarValue {
    Integer(IntegerValue),
    Float(FloatValue),
    Bool(bool),
    Enum(EnumValue),
    Inline(crate::inline_value::InlineValue),
}

impl ScalarValue {
    pub const fn ty(self) -> ScalarType {
        match self {
            Self::Integer(value) => ScalarType::Integer(value.ty),
            Self::Float(value) => ScalarType::Float(value.ty),
            Self::Bool(_) => ScalarType::Bool,
            Self::Enum(value) => ScalarType::Enum(value.enum_id),
            Self::Inline(value) => ScalarType::Inline(value.ty),
        }
    }

    /// The value's storage bytes in the target's byte order. Native code
    /// generation targets the host, so the host order is the target's.
    pub fn data_bytes(self) -> Vec<u8> {
        match self {
            Self::Integer(value) => match value.ty.bit_width() {
                8 => vec![value.bits as u8],
                16 => (value.bits as u16).to_ne_bytes().to_vec(),
                32 => (value.bits as u32).to_ne_bytes().to_vec(),
                64 => value.bits.to_ne_bytes().to_vec(),
                width => unreachable!("canonical Doria integer has unsupported width {width}"),
            },
            Self::Float(value) => match value.ty {
                FloatType::Float32 => (value.bits as u32).to_ne_bytes().to_vec(),
                FloatType::Float64 => value.bits.to_ne_bytes().to_vec(),
            },
            Self::Bool(value) => vec![u8::from(value)],
            Self::Enum(value) => (value.case_id.index as u32).to_ne_bytes().to_vec(),
            Self::Inline(value) => {
                if value.ty.storage_bytes() == 8 {
                    (value.bits as u64).to_ne_bytes().to_vec()
                } else {
                    value.bits.to_ne_bytes().to_vec()
                }
            }
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct Local {
    pub id: LocalId,
    pub name: String,
    pub ty: Type,
    pub writable: bool,
    pub owned: bool,
    pub synthetic: bool,
    /// The source binding the local lowers, when it lowers one: a
    /// parameter, a receiver, a declared local, a loop, catch or match
    /// binding, or a closure capture. A backend that keeps its own place
    /// for a binding (PHP output) reaches the local's value there through
    /// this identity. Temporaries and compiler-introduced locals have none.
    pub binding: Option<BindingId>,
}

impl Local {
    /// Whether an element of the collection or typed array region this
    /// local holds may be replaced or borrowed writably through it. A
    /// writable binding of a readonly region gives no writable access.
    pub fn writes_elements(&self) -> bool {
        self.writable && !matches!(self.ty, Type::Region(region) if !region.is_writable())
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Type {
    Scalar(ScalarType),
    String,
    /// A borrowed region: a byte region over `Bytes` or a string's bytes,
    /// or a typed array region over a `T[]` (Decisions 0110 and 0148
    /// section 8). Both are the inline data pointer and length.
    Region(RegionType),
    NullableRegion(RegionType),
    Mixed,
    NullableScalar(ScalarType),
    NullableString,
    NullableMixed,
    Interface(InterfaceTypeId),
    NullableInterface(InterfaceTypeId),
    Class(ClassId),
    NullableClass(ClassId),
    SharedReference(SharedPayload),
    WeakReference(SharedPayload),
    NullableSharedReference(SharedPayload),
    NullableWeakReference(SharedPayload),
    WritableSharedReference(SharedPayload),
    WritableWeakReference(SharedPayload),
    NullableWritableSharedReference(SharedPayload),
    NullableWritableWeakReference(SharedPayload),
    ReadonlySharedReferenceAccess(SharedPayload),
    WritableSharedReferenceAccess(SharedPayload),
    NullableReadonlySharedReferenceAccess(SharedPayload),
    NullableWritableSharedReferenceAccess(SharedPayload),
    Collection(CollectionTypeId),
    NullableCollection(CollectionTypeId),
    PayloadEnum(PayloadEnumType),
    NullablePayloadEnum(PayloadEnumType),
    Function(FunctionTypeId),
    NullableFunction(FunctionTypeId),
    ClosureEnvironment(Option<ClosureEnvironmentLayoutId>),
    /// A foreign struct or union (Decision 0148 section 6): an inline Copy
    /// value held in memory with its C layout. It needs no cleanup.
    ForeignAggregate(ForeignAggregateType),
    /// `?Name` of a foreign struct or union: the value in the nullable
    /// inline layout its type records, a presence byte and the C layout.
    NullableForeignAggregate(ForeignAggregateType),
}

/// What a region views and the access it grants (Decision 0110's byte
/// regions, generalized to typed array regions by Decision 0148 section 8).
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegionType {
    pub access: ByteRegionKind,
    /// The `T[]` whose elements a typed array region views; `None` for a
    /// byte region over `Bytes` or a string's UTF-8 bytes.
    pub array: Option<CollectionTypeId>,
}

impl RegionType {
    /// A byte region with `access`.
    pub const fn bytes(access: ByteRegionKind) -> Self {
        Self {
            access,
            array: None,
        }
    }

    pub const fn is_writable(self) -> bool {
        self.access.is_writable()
    }

    /// The same view with `access`, as a readonly reborrow of a writable
    /// region has.
    pub const fn with_access(self, access: ByteRegionKind) -> Self {
        Self { access, ..self }
    }
}

/// A foreign struct or union as a value type: its definition and the size
/// and alignment of its C layout on the native target, so storage for one
/// is sized without a lookup. `?Name` stores the value in the shared
/// nullable inline layout (`crate::enums::nullable_inline_layout`): a
/// presence byte at offset 0 and the C layout at `nullable_payload_offset`.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ForeignAggregateType {
    pub id: ForeignAggregateId,
    pub size: u32,
    pub align: u32,
    pub nullable_size: u32,
    pub nullable_payload_offset: u32,
}

impl ForeignAggregateType {
    pub const fn storage_size(self, nullable: bool) -> u32 {
        if nullable {
            self.nullable_size
        } else {
            self.size
        }
    }
}

#[derive(
    Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord,
)]
pub struct ForeignAggregateId(pub usize);

/// A foreign struct or union of the program: its canonical name and its C
/// layout on the native target, which field accesses, the C ABI
/// classification and MIR validation read.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ForeignAggregateDefinition {
    pub id: ForeignAggregateId,
    pub name: String,
    pub layout: std::sync::Arc<crate::c_layout::CRecord>,
}

impl ForeignAggregateDefinition {
    /// The value type, or `None` when the C layout or its nullable form does
    /// not fit the 32-bit sizes MIR storage uses.
    pub fn checked_ty(&self) -> Option<ForeignAggregateType> {
        let shape = crate::enums::LayoutShape {
            size: u32::try_from(self.layout.size).ok()?,
            align: u32::try_from(self.layout.align).ok()?,
        };
        let nullable = crate::enums::nullable_inline_layout(shape).ok()?;
        Some(ForeignAggregateType {
            id: self.id,
            size: shape.size,
            align: shape.align,
            nullable_size: nullable.size,
            nullable_payload_offset: nullable.payload_offset,
        })
    }

    pub fn ty(&self) -> ForeignAggregateType {
        self.checked_ty()
            .expect("a lowered foreign layout and its nullable form fit in u32")
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PayloadEnumType {
    pub id: EnumId,
    pub capabilities: EnumCapabilities,
    pub size: u32,
    pub align: u32,
    pub nullable_size: u32,
    pub nullable_payload_offset: u32,
}

impl PayloadEnumType {
    pub const fn storage_size(self, nullable: bool) -> u32 {
        if nullable {
            self.nullable_size
        } else {
            self.size
        }
    }
}

/// How a collection stores an element held inline by value: a payload enum
/// or a foreign struct or union, each also as `?T` in the shared nullable
/// inline layout. The collection runtime copies `size` bytes per element
/// at a stride rounded to `align`. An access that may find no element
/// builds the value's nullable form from `value_size`, `nullable_size` and
/// `nullable_payload_offset`. Only a payload enum's elements have drop
/// glue; a foreign aggregate is bytes (Decision 0148 section 6).
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct InlineElementStorage {
    pub size: u32,
    pub align: u32,
    pub nullable: bool,
    pub value_size: u32,
    pub nullable_size: u32,
    pub nullable_payload_offset: u32,
    /// The element's payload enum, when it is one.
    pub payload_enum: Option<PayloadEnumType>,
}

impl InlineElementStorage {
    /// The inline storage of elements of type `ty`, or `None` when the
    /// collection stores them another way.
    pub const fn of(ty: Type) -> Option<Self> {
        let (value_size, align, nullable_size, nullable_payload_offset, nullable, payload_enum) =
            match ty {
                Type::PayloadEnum(payload) | Type::NullablePayloadEnum(payload) => (
                    payload.size,
                    payload.align,
                    payload.nullable_size,
                    payload.nullable_payload_offset,
                    matches!(ty, Type::NullablePayloadEnum(_)),
                    Some(payload),
                ),
                Type::ForeignAggregate(aggregate) | Type::NullableForeignAggregate(aggregate) => (
                    aggregate.size,
                    aggregate.align,
                    aggregate.nullable_size,
                    aggregate.nullable_payload_offset,
                    matches!(ty, Type::NullableForeignAggregate(_)),
                    None,
                ),
                _ => return None,
            };
        Some(Self {
            size: if nullable { nullable_size } else { value_size },
            align,
            nullable,
            value_size,
            nullable_size,
            nullable_payload_offset,
            payload_enum,
        })
    }

    /// The stored element with `nullable` stored nullability.
    pub const fn with_nullable(self, nullable: bool) -> Self {
        Self {
            size: if nullable {
                self.nullable_size
            } else {
                self.value_size
            },
            nullable,
            ..self
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SharedPayload {
    Class(ClassId),
    Collection(CollectionTypeId),
    Interface(InterfaceTypeId),
}

impl SharedPayload {
    pub const fn from_type(ty: Type) -> Option<Self> {
        match ty {
            Type::Class(class) => Some(Self::Class(class)),
            Type::Collection(collection) => Some(Self::Collection(collection)),
            Type::Interface(interface) => Some(Self::Interface(interface)),
            _ => None,
        }
    }

    pub const fn ty(self) -> Type {
        match self {
            Self::Class(class) => Type::Class(class),
            Self::Collection(collection) => Type::Collection(collection),
            Self::Interface(interface) => Type::Interface(interface),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct SharedAccessType {
    pub payload: SharedPayload,
    pub writable: bool,
    pub nullable: bool,
}

impl SharedAccessType {
    pub const fn into_type(self) -> Type {
        match (self.nullable, self.writable) {
            (false, false) => Type::ReadonlySharedReferenceAccess(self.payload),
            (false, true) => Type::WritableSharedReferenceAccess(self.payload),
            (true, false) => Type::NullableReadonlySharedReferenceAccess(self.payload),
            (true, true) => Type::NullableWritableSharedReferenceAccess(self.payload),
        }
    }
}

impl Type {
    /// A present region with writable access.
    pub const fn is_writable_region(self) -> bool {
        matches!(self, Self::Region(region) if region.is_writable())
    }

    /// The collection definition whose elements an element operation reads
    /// or replaces through a value of this type: a collection's own, or the
    /// `T[]` a typed array region views (Decision 0148 section 8). A region
    /// is a view of the array's storage, so `CollectionIndex`,
    /// `DictionaryGet` by position, `CollectionElement` places and
    /// `AssignCollectionIndex` take either as their collection.
    pub const fn element_collection(self) -> Option<CollectionTypeId> {
        match self {
            Self::Collection(collection) => Some(collection),
            Self::Region(region) => region.array,
            _ => None,
        }
    }

    pub const ERROR: Self = Self::Interface(InterfaceTypeId::ERROR);
    pub const NULLABLE_ERROR: Self = Self::NullableInterface(InterfaceTypeId::ERROR);

    pub fn interface_implementing_type(self) -> Option<ImplementingType> {
        match self {
            Self::Class(class) | Self::NullableClass(class) => Some(ImplementingType::Class(class)),
            Self::Collection(collection) | Self::NullableCollection(collection) => {
                Some(ImplementingType::Collection(collection))
            }
            Self::Scalar(ScalarType::Inline(ty)) | Self::NullableScalar(ScalarType::Inline(ty)) => {
                ty.nominal_class().map(ImplementingType::Class)
            }
            _ => None,
        }
    }

    pub const fn shared_payload(self) -> Option<SharedPayload> {
        match self {
            Self::SharedReference(payload)
            | Self::WeakReference(payload)
            | Self::NullableSharedReference(payload)
            | Self::NullableWeakReference(payload)
            | Self::WritableSharedReference(payload)
            | Self::WritableWeakReference(payload)
            | Self::NullableWritableSharedReference(payload)
            | Self::NullableWritableWeakReference(payload)
            | Self::ReadonlySharedReferenceAccess(payload)
            | Self::WritableSharedReferenceAccess(payload)
            | Self::NullableReadonlySharedReferenceAccess(payload)
            | Self::NullableWritableSharedReferenceAccess(payload) => Some(payload),
            _ => None,
        }
    }

    /// Whether a handle holds a value of this type: a class value or the
    /// strong claim of a `SharedReference<T>` or `WritableSharedReference<T>`
    /// (Decision 0148 section 11). [`Program::handle_carrier`] says how.
    pub const fn is_handle_value(self) -> bool {
        matches!(
            self,
            Self::Class(_) | Self::SharedReference(_) | Self::WritableSharedReference(_)
        )
    }

    pub const fn shared_interface(self) -> Option<InterfaceTypeId> {
        match self.shared_payload() {
            Some(SharedPayload::Interface(interface)) => Some(interface),
            _ => None,
        }
    }

    pub const fn has_move_ownership(self) -> bool {
        matches!(
            self,
            Self::Mixed
                | Self::Region(RegionType {
                    access: ByteRegionKind::Writable,
                    ..
                })
                | Self::NullableRegion(RegionType {
                    access: ByteRegionKind::Writable,
                    ..
                })
                | Self::NullableMixed
                | Self::Interface(_)
                | Self::NullableInterface(_)
                | Self::Class(_)
                | Self::NullableClass(_)
                | Self::SharedReference(_)
                | Self::WeakReference(_)
                | Self::NullableSharedReference(_)
                | Self::NullableWeakReference(_)
                | Self::WritableSharedReference(_)
                | Self::WritableWeakReference(_)
                | Self::NullableWritableSharedReference(_)
                | Self::NullableWritableWeakReference(_)
                | Self::ReadonlySharedReferenceAccess(_)
                | Self::WritableSharedReferenceAccess(_)
                | Self::NullableReadonlySharedReferenceAccess(_)
                | Self::NullableWritableSharedReferenceAccess(_)
                | Self::Collection(_)
                | Self::NullableCollection(_)
                | Self::PayloadEnum(PayloadEnumType {
                    capabilities: EnumCapabilities { copy: false, .. },
                    ..
                })
                | Self::NullablePayloadEnum(PayloadEnumType {
                    capabilities: EnumCapabilities { copy: false, .. },
                    ..
                })
                | Self::Function(_)
                | Self::NullableFunction(_)
        )
    }

    /// Copy capability does not remove an independently owned value's cleanup.
    /// Strings use their separate implicit local-cleanup transport.
    pub const fn requires_owned_cleanup(self) -> bool {
        self.has_move_ownership()
            || matches!(
                self,
                Self::Scalar(ScalarType::Inline(ty))
                    | Self::NullableScalar(ScalarType::Inline(ty))
                    if ty.requires_owned_cleanup()
            )
            || matches!(
                self,
                Self::PayloadEnum(PayloadEnumType {
                    capabilities: EnumCapabilities {
                        needs_drop: true,
                        ..
                    },
                    ..
                }) | Self::NullablePayloadEnum(PayloadEnumType {
                    capabilities: EnumCapabilities {
                        needs_drop: true,
                        ..
                    },
                    ..
                })
            )
    }

    pub const fn managed_inline_carrier(
        self,
    ) -> Option<(crate::inline_value::InlineValueType, bool)> {
        match self {
            Self::Scalar(ScalarType::Inline(ty)) if ty.requires_owned_cleanup() => {
                Some((ty, false))
            }
            Self::NullableScalar(ScalarType::Inline(ty)) if ty.requires_owned_cleanup() => {
                Some((ty, true))
            }
            _ => None,
        }
    }

    /// Carrier ownership is independent of a returned value's retained sources.
    pub const fn borrows_returned_value(self, return_borrow: Option<ReturnBorrow>) -> bool {
        self.has_move_ownership()
            && matches!(
                return_borrow,
                Some(ReturnBorrow {
                    kind: ReturnBorrowKind::Value,
                    ..
                })
            )
    }

    pub const fn shared_access(self) -> Option<SharedAccessType> {
        match self {
            Self::ReadonlySharedReferenceAccess(payload) => Some(SharedAccessType {
                payload,
                writable: false,
                nullable: false,
            }),
            Self::WritableSharedReferenceAccess(payload) => Some(SharedAccessType {
                payload,
                writable: true,
                nullable: false,
            }),
            Self::NullableReadonlySharedReferenceAccess(payload) => Some(SharedAccessType {
                payload,
                writable: false,
                nullable: true,
            }),
            Self::NullableWritableSharedReferenceAccess(payload) => Some(SharedAccessType {
                payload,
                writable: true,
                nullable: true,
            }),
            _ => None,
        }
    }
}

impl From<ScalarType> for Type {
    fn from(value: ScalarType) -> Self {
        Self::Scalar(value)
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct BasicBlock {
    pub id: BlockId,
    pub statements: Vec<Statement>,
    pub terminator: Terminator,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum Operand {
    /// The length of a region local: bytes of a byte region, elements of a
    /// typed array region.
    RegionLength(LocalId),
    /// Byte `index` of the byte region `region`. An element of a typed
    /// array region is read as an element of its `T[]`
    /// ([`Type::element_collection`]).
    RegionIndex {
        region: LocalId,
        index: Box<Rvalue>,
        index_span: Span,
    },
    Scalar(ScalarValue),
    /// A read of a named constant. `value` is the constant's value, which
    /// every backend uses; PHP output writes the constant's name.
    Constant {
        constant: ConstantId,
        value: ScalarValue,
    },
    Local(LocalId),
    NullablePayload(LocalId),
    Static(StaticId),
    Property {
        object: LocalId,
        property: PropertyId,
    },
    CollectionLength(LocalId),
    CollectionIteratorPosition {
        receiver: LocalId,
        vtable: InterfaceVtableId,
    },
    CollectionIndex {
        index_span: Span,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        remove: bool,
    },
    CollectionKeyAt {
        index_span: Span,
        collection: LocalId,
        offset: Box<Rvalue>,
    },
    MixedPayload {
        mixed: LocalId,
        tag: MixedTag,
    },
    StringIntrinsic(Box<StringIntrinsicCall>),
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StringIntrinsicKind {
    /// Compiler-private unboxed Hashable operation over exact UTF-8 bytes.
    Hash,
    GraphemeLength,
    DisplayWidth,
    /// Compiler-private: the end of the grapheme cluster at a byte offset
    /// (Decision 0147's `$text->graphemes` cursor).
    GraphemeBoundaryAfter,
    /// Compiler-private: the text between two cluster boundaries.
    TextBetween,
    ByteLength,
    IsEmpty,
    ToBytes,
    Trim,
    TrimStart,
    TrimEnd,
    Lower,
    Upper,
    LowerFirst,
    UpperFirst,
    Contains,
    StartsWith,
    EndsWith,
    ContainsIgnoreCase,
    StartsWithIgnoreCase,
    EndsWithIgnoreCase,
    EqualsIgnoreCase,
    IndexOf,
    LastIndexOf,
    IndexOfIgnoreCase,
    LastIndexOfIgnoreCase,
    CountOccurrences,
    Replace,
    Split,
    Join,
    Slice,
    Repeat,
    PadStart,
    PadEnd,
    FromBytes,
    /// Compiler-private, failure-only bounded Doria string presentation.
    AssertionQuote,
    /// Compiler-private, failure-only grapheme-aware assertion difference.
    AssertionDifference,
    /// Compiler-private, failure-only byte-aware assertion difference.
    AssertionBytesDifference,
    /// Compiler-private, failure-only exact collection-count difference.
    AssertionCountDifference,
    /// Compiler-private, failure-only bounded checked-Error presentation.
    AssertionErrorPresentation,
    /// Compiler-private, failure-only bounded public collection presentation.
    AssertionCollectionPresentation,
}

impl StringIntrinsicKind {
    /// The operation's name in Doria source: a `String` method, a string
    /// property, or for a compiler-private operation its name in angle
    /// brackets.
    pub const fn source_name(self) -> &'static str {
        use StringIntrinsicKind as Kind;
        match self {
            Kind::Hash => "<hash>",
            Kind::GraphemeLength => "length",
            Kind::DisplayWidth => "displayWidth",
            Kind::GraphemeBoundaryAfter => "<graphemeBoundaryAfter>",
            Kind::TextBetween => "<textBetween>",
            Kind::ByteLength => "byteLength",
            Kind::IsEmpty => "isEmpty",
            Kind::ToBytes => "bytes",
            Kind::Trim => "trim",
            Kind::TrimStart => "trimStart",
            Kind::TrimEnd => "trimEnd",
            Kind::Lower => "lower",
            Kind::Upper => "upper",
            Kind::LowerFirst => "lowerFirst",
            Kind::UpperFirst => "upperFirst",
            Kind::Contains => "contains",
            Kind::StartsWith => "startsWith",
            Kind::EndsWith => "endsWith",
            Kind::ContainsIgnoreCase => "containsIgnoreCase",
            Kind::StartsWithIgnoreCase => "startsWithIgnoreCase",
            Kind::EndsWithIgnoreCase => "endsWithIgnoreCase",
            Kind::EqualsIgnoreCase => "equalsIgnoreCase",
            Kind::IndexOf => "indexOf",
            Kind::LastIndexOf => "lastIndexOf",
            Kind::IndexOfIgnoreCase => "indexOfIgnoreCase",
            Kind::LastIndexOfIgnoreCase => "lastIndexOfIgnoreCase",
            Kind::CountOccurrences => "countOccurrences",
            Kind::Replace => "replace",
            Kind::Split => "split",
            Kind::Join => "join",
            Kind::Slice => "slice",
            Kind::Repeat => "repeat",
            Kind::PadStart => "padStart",
            Kind::PadEnd => "padEnd",
            Kind::FromBytes => "fromBytes",
            Kind::AssertionQuote => "<assertionQuote>",
            Kind::AssertionDifference => "<assertionDifference>",
            Kind::AssertionBytesDifference => "<assertionBytesDifference>",
            Kind::AssertionCountDifference => "<assertionCountDifference>",
            Kind::AssertionErrorPresentation => "<assertionErrorPresentation>",
            Kind::AssertionCollectionPresentation => "<assertionCollectionPresentation>",
        }
    }

    /// Whether source reads the operation as a property of a string.
    pub const fn is_property(self) -> bool {
        matches!(
            self,
            Self::GraphemeLength
                | Self::DisplayWidth
                | Self::ByteLength
                | Self::IsEmpty
                | Self::ToBytes
        )
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct StringIntrinsicCall {
    pub kind: StringIntrinsicKind,
    pub args: Vec<Rvalue>,
    pub result: Type,
    pub span: Span,
    pub argument_spans: Vec<Span>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum ClosureCaptureOperand {
    BorrowLocal { local: LocalId, writable: bool },
    CopyValue(Rvalue),
    MoveValue(Rvalue),
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum FunctionExpression {
    Create {
        function_type: FunctionTypeId,
        descriptor: ClosureDescriptorId,
        captures: Vec<ClosureCaptureOperand>,
        span: Span,
    },
    Local {
        function_type: FunctionTypeId,
        local: LocalId,
        transfer: bool,
    },
    Property {
        function_type: FunctionTypeId,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        function_type: FunctionTypeId,
        function: FunctionId,
        return_borrow: Option<ReturnBorrow>,
        args: Vec<Rvalue>,
        span: Span,
    },
    CollectionIndex {
        index_span: Span,
        function_type: FunctionTypeId,
        collection: LocalId,
        index: Box<Rvalue>,
        positional: bool,
        remove: bool,
    },
    MixedPayload {
        function_type: FunctionTypeId,
        mixed: LocalId,
        transfer: bool,
    },
    AssumePresent {
        function_type: FunctionTypeId,
        value: Box<NullableFunctionExpression>,
    },
}

impl FunctionExpression {
    pub const fn function_type(&self) -> FunctionTypeId {
        match self {
            Self::Create { function_type, .. }
            | Self::Local { function_type, .. }
            | Self::Property { function_type, .. }
            | Self::Call { function_type, .. }
            | Self::CollectionIndex { function_type, .. }
            | Self::MixedPayload { function_type, .. }
            | Self::AssumePresent { function_type, .. } => *function_type,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableFunctionExpression {
    Null {
        function_type: FunctionTypeId,
    },
    Present(FunctionExpression),
    Local {
        function_type: FunctionTypeId,
        local: LocalId,
        transfer: bool,
    },
    Property {
        function_type: FunctionTypeId,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        function_type: FunctionTypeId,
        function: FunctionId,
        return_borrow: Option<ReturnBorrow>,
        args: Vec<Rvalue>,
        span: Span,
    },
    DictionaryGet {
        index_span: Span,
        function_type: FunctionTypeId,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
    },
    CollectionIndex {
        index_span: Span,
        function_type: FunctionTypeId,
        collection: LocalId,
        index: Box<Rvalue>,
        positional: bool,
        remove: bool,
    },
}

impl NullableFunctionExpression {
    pub const fn function_type(&self) -> FunctionTypeId {
        match self {
            Self::Null { function_type }
            | Self::Local { function_type, .. }
            | Self::Property { function_type, .. }
            | Self::Call { function_type, .. } => *function_type,
            Self::DictionaryGet { function_type, .. }
            | Self::CollectionIndex { function_type, .. } => *function_type,
            Self::Present(value) => value.function_type(),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum Rvalue {
    Value(ValueExpression),
    String(StringExpression),
    Region(RegionExpression),
    NullableRegion(NullableRegionExpression),
    Mixed(MixedExpression),
    NullableScalar(NullableScalarExpression),
    NullableString(NullableStringExpression),
    NullableMixed(NullableMixedExpression),
    Interface(InterfaceExpression),
    NullableInterface(NullableInterfaceExpression),
    Class(ClassExpression),
    NullableClass(NullableClassExpression),
    SharedReference(SharedReferenceExpression),
    WeakReference(WeakReferenceExpression),
    NullableSharedReference(NullableSharedReferenceExpression),
    NullableWeakReference(NullableWeakReferenceExpression),
    WritableSharedReference(WritableSharedReferenceExpression),
    WritableWeakReference(WritableWeakReferenceExpression),
    NullableWritableSharedReference(NullableWritableSharedReferenceExpression),
    NullableWritableWeakReference(NullableWritableWeakReferenceExpression),
    SharedReferenceAccess(SharedReferenceAccessExpression),
    NullableSharedReferenceAccess(NullableSharedReferenceAccessExpression),
    Collection(CollectionExpression),
    NullableCollection(NullableCollectionExpression),
    PayloadEnum(PayloadEnumExpression),
    NullablePayloadEnum(NullablePayloadEnumExpression),
    Function(FunctionExpression),
    NullableFunction(NullableFunctionExpression),
    ForeignAggregate(ForeignAggregateExpression),
    NullableForeignAggregate(NullableForeignAggregateExpression),
}

/// A foreign struct or union value (Decision 0148 section 6). Each form
/// produces the value's bytes; storing one copies them.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum ForeignAggregateExpression {
    /// `new Name(...)`: every byte zero, then each field stored at its
    /// offset in order. A union stores at most one member.
    Construct {
        ty: ForeignAggregateType,
        fields: Vec<ForeignFieldValue>,
        span: Span,
    },
    /// A copy of the value `local` holds.
    Local {
        ty: ForeignAggregateType,
        local: LocalId,
    },
    /// A copy of the value the stored property `property` of the class
    /// value `object` holds.
    Property {
        ty: ForeignAggregateType,
        object: LocalId,
        property: PropertyId,
    },
    /// A copy of the value the static property `id` holds.
    Static {
        ty: ForeignAggregateType,
        id: StaticId,
    },
    Call {
        ty: ForeignAggregateType,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    /// A copy of the value the `?Name` local `local` holds, which checking
    /// has narrowed to present.
    NullableLocalAssumeNonNull {
        ty: ForeignAggregateType,
        local: LocalId,
    },
    /// A copy of the element of the collection `collection` at `index`: a
    /// position of a `List<Name>` or `Name[]` when `positional`, otherwise
    /// a key of a Dictionary family. With `remove` the element leaves the
    /// collection (`removeAt`) and the copy is its value. A missing element
    /// panics as indexing does.
    CollectionIndex {
        ty: ForeignAggregateType,
        collection: LocalId,
        index: Box<Rvalue>,
        index_span: Span,
        positional: bool,
        remove: bool,
    },
    /// A copy of the payload of the `mixed` local `mixed`, which a
    /// dominating exact `is` proved holds a `ty` value.
    MixedPayload {
        ty: ForeignAggregateType,
        mixed: LocalId,
    },
}

impl ForeignAggregateExpression {
    pub const fn ty(&self) -> ForeignAggregateType {
        match self {
            Self::Construct { ty, .. }
            | Self::Local { ty, .. }
            | Self::Property { ty, .. }
            | Self::Static { ty, .. }
            | Self::Call { ty, .. }
            | Self::NullableLocalAssumeNonNull { ty, .. }
            | Self::CollectionIndex { ty, .. }
            | Self::MixedPayload { ty, .. } => *ty,
        }
    }
}

/// A `?Name` value of a foreign struct or union (Decision 0148 section 6).
/// Each form produces the value's bytes in the nullable inline layout of
/// its type; storing one copies them.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableForeignAggregateExpression {
    Null(ForeignAggregateType),
    Present(ForeignAggregateExpression),
    Local {
        ty: ForeignAggregateType,
        local: LocalId,
    },
    Property {
        ty: ForeignAggregateType,
        object: LocalId,
        property: PropertyId,
    },
    Static {
        ty: ForeignAggregateType,
        id: StaticId,
    },
    Call {
        ty: ForeignAggregateType,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    /// A copy of the element of the collection of `?Name` values
    /// `collection` at `index`, as
    /// `ForeignAggregateExpression::CollectionIndex` reads one.
    CollectionIndex {
        ty: ForeignAggregateType,
        collection: LocalId,
        index: Box<Rvalue>,
        index_span: Span,
        positional: bool,
        remove: bool,
    },
    /// An element that may be absent: `get`, `pop` and the Deque and
    /// Dictionary accessors `access` names, with `key` the position or key
    /// it reads. `stored_nullable` says whether the collection stores
    /// `?Name`, so a present element may itself be `null`.
    CollectionGet {
        ty: ForeignAggregateType,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
        stored_nullable: bool,
        index_span: Span,
    },
}

impl NullableForeignAggregateExpression {
    pub const fn ty(&self) -> ForeignAggregateType {
        match self {
            Self::Null(ty)
            | Self::Local { ty, .. }
            | Self::Property { ty, .. }
            | Self::Static { ty, .. }
            | Self::Call { ty, .. }
            | Self::CollectionIndex { ty, .. }
            | Self::CollectionGet { ty, .. } => *ty,
            Self::Present(value) => value.ty(),
        }
    }
}

/// Storage that holds an inline Copy value in place (Decision 0148
/// sections 6 and 7): a local, a narrowed nullable local, a stored class
/// property, a static property, a collection element or a region element.
/// A foreign field access finds its aggregate here, so a write through a
/// property changes the object or the static, and `Pointer::to` addresses
/// the same storage.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InlinePlace {
    Local(LocalId),
    /// The value of the `?Name` or `?T` local `local`, which checking has
    /// narrowed to present, in place at its payload offset.
    NullableLocalAssumeNonNull(LocalId),
    Property {
        object: LocalId,
        property: PropertyId,
    },
    /// The value of a stored `?Name` property, which the enclosing
    /// null-safe access found present, in place at its payload offset.
    NullablePropertyAssumeNonNull {
        object: LocalId,
        property: PropertyId,
    },
    Static(StaticId),
    /// The value of a `?Name` static property, which the enclosing
    /// null-safe access found present, in place at its payload offset.
    NullableStaticAssumeNonNull(StaticId),
    /// The element of the collection `collection` at the position or key
    /// `index` holds, in its slot, as
    /// `ForeignAggregateExpression::CollectionIndex` finds it.
    CollectionElement {
        collection: LocalId,
        index: LocalId,
        positional: bool,
        index_span: Span,
    },
    /// The value of the `?Name` element `CollectionElement` would name,
    /// which the enclosing null-safe access found present, in place at its
    /// payload offset.
    NullableCollectionElementAssumeNonNull {
        collection: LocalId,
        index: LocalId,
        positional: bool,
        index_span: Span,
    },
}

impl fmt::Display for ForeignAggregateExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Construct { ty, fields, .. } => {
                let fields = fields
                    .iter()
                    .map(|field| format!("@{}: {}", field.offset, field.value))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(formatter, "foreign_aggregate#{}{{{fields}}}", ty.id.0)
            }
            Self::Local { local, .. } => {
                write!(formatter, "copy local{}", local.0)
            }
            Self::Property {
                object, property, ..
            } => write!(
                formatter,
                "copy local{}->property{}",
                object.0, property.index
            ),
            Self::Static { id, .. } => {
                write!(formatter, "copy static{}", id.0)
            }
            Self::Call { function, args, .. } => {
                let args = args
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(formatter, "call fn{}({args})", function.0)
            }
            Self::NullableLocalAssumeNonNull { local, .. } => {
                write!(formatter, "copy assume_non_null(local{})", local.0)
            }
            Self::CollectionIndex {
                collection,
                index,
                remove,
                ..
            } => write_collection_index(formatter, *collection, index, *remove),
            Self::MixedPayload { mixed, .. } => {
                write!(formatter, "copy payload(local{})", mixed.0)
            }
        }
    }
}

fn write_collection_index(
    formatter: &mut fmt::Formatter<'_>,
    collection: LocalId,
    index: &Rvalue,
    remove: bool,
) -> fmt::Result {
    if remove {
        write!(formatter, "remove local{}[{index}]", collection.0)
    } else {
        write!(formatter, "copy local{}[{index}]", collection.0)
    }
}

impl fmt::Display for NullableForeignAggregateExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null(ty) => write!(formatter, "null(?foreign_aggregate#{})", ty.id.0),
            Self::Present(value) => write!(formatter, "present({value})"),
            Self::Local { local, .. } => write!(formatter, "copy local{}", local.0),
            Self::Property {
                object, property, ..
            } => write!(
                formatter,
                "copy local{}->property{}",
                object.0, property.index
            ),
            Self::Static { id, .. } => write!(formatter, "copy static{}", id.0),
            Self::Call { function, args, .. } => {
                let args = args
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(formatter, "call fn{}({args})", function.0)
            }
            Self::CollectionIndex {
                collection,
                index,
                remove,
                ..
            } => write_collection_index(formatter, *collection, index, *remove),
            Self::CollectionGet {
                collection,
                key,
                access,
                ..
            } => write!(formatter, "{access:?} local{}[{key}]", collection.0),
        }
    }
}

impl InlinePlace {
    /// The place that holds the `?T` value whose present payload this
    /// narrowed place is, or `None` for a place that is not narrowed.
    pub fn nullable_holder(self) -> Option<Self> {
        match self {
            Self::NullableLocalAssumeNonNull(local) => Some(Self::Local(local)),
            Self::NullablePropertyAssumeNonNull { object, property } => {
                Some(Self::Property { object, property })
            }
            Self::NullableStaticAssumeNonNull(id) => Some(Self::Static(id)),
            Self::NullableCollectionElementAssumeNonNull {
                collection,
                index,
                positional,
                index_span,
            } => Some(Self::CollectionElement {
                collection,
                index,
                positional,
                index_span,
            }),
            Self::Local(_)
            | Self::Property { .. }
            | Self::Static(_)
            | Self::CollectionElement { .. } => None,
        }
    }

    /// The stored class property this place is in, narrowed or not, as its
    /// object local and property.
    pub fn stored_property(self) -> Option<(LocalId, PropertyId)> {
        match self.nullable_holder().unwrap_or(self) {
            Self::Property { object, property } => Some((object, property)),
            _ => None,
        }
    }
}

impl fmt::Display for InlinePlace {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(local) => write!(formatter, "local{}", local.0),
            Self::NullableLocalAssumeNonNull(local) => {
                write!(formatter, "assume_non_null(local{})", local.0)
            }
            Self::Property { object, property } => {
                write!(formatter, "local{}->property{}", object.0, property.index)
            }
            Self::NullablePropertyAssumeNonNull { object, property } => write!(
                formatter,
                "assume_non_null(local{}->property{})",
                object.0, property.index
            ),
            Self::Static(id) => write!(formatter, "static{}", id.0),
            Self::NullableStaticAssumeNonNull(id) => {
                write!(formatter, "assume_non_null(static{})", id.0)
            }
            Self::CollectionElement {
                collection, index, ..
            } => write!(formatter, "local{}[local{}]", collection.0, index.0),
            Self::NullableCollectionElementAssumeNonNull {
                collection, index, ..
            } => write!(
                formatter,
                "assume_non_null(local{}[local{}])",
                collection.0, index.0
            ),
        }
    }
}

/// One field a construction stores: `value`, of the field's type, at
/// `offset` bytes from the start of the aggregate.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ForeignFieldValue {
    pub offset: u64,
    pub value: Rvalue,
    /// A fixed-length array field `T[N]` supplied from a region (Decision
    /// 0148 section 6, amended 2026-11-16): `Some(N)`, and `value` is a
    /// readonly typed array region whose `N` elements are copied. Another
    /// length panics with P1704 at the construction.
    pub copied_elements: Option<u64>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum OwnedSharedTemporary {
    Strong,
    Weak,
    WritableStrong,
    WritableWeak,
    ReadonlyAccess,
    WritableAccess,
}

/// A collection element read where it is stored: `collection[index]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElementPlace<'a> {
    pub collection: LocalId,
    pub index: &'a Rvalue,
    /// True when `index` is a position in the collection rather than a key.
    pub positional: bool,
    pub index_span: Span,
}

impl<'a> ElementPlace<'a> {
    fn new(
        collection: LocalId,
        index: &'a Rvalue,
        positional: bool,
        index_span: Span,
    ) -> Option<Self> {
        Some(Self {
            collection,
            index,
            positional,
            index_span,
        })
    }

    fn of_value(value: &'a ValueExpression) -> Option<Self> {
        let operand = match value {
            ValueExpression::Integer(IntegerExpression::Use { operand, .. })
            | ValueExpression::Float(FloatExpression::Use { operand, .. })
            | ValueExpression::Bool(BoolExpression::Use { operand })
            | ValueExpression::Enum(EnumExpression::Use { operand, .. })
            | ValueExpression::Inline(InlineValueExpression::Use { operand, .. }) => operand,
            _ => return None,
        };
        match operand {
            Operand::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove: false,
            } => Self::new(*collection, index, *positional, *index_span),
            _ => None,
        }
    }

    fn of_class(value: &'a ClassExpression) -> Option<Self> {
        match value {
            ClassExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                transfer: false,
                ..
            } => Self::new(*collection, index, *positional, *index_span),
            ClassExpression::Upcast { value, .. } => Self::of_class(value),
            _ => None,
        }
    }

    fn of_interface(value: &'a InterfaceValue) -> Option<Self> {
        match value {
            InterfaceValue::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove: false,
            } => Self::new(*collection, index, *positional, *index_span),
            InterfaceValue::Upcast { source, .. } => Self::of_interface(&source.value),
            InterfaceValue::FromClass { object, .. } => Self::of_class(object),
            InterfaceValue::FromValue { value, .. } => value.collection_element_place(),
            _ => None,
        }
    }
}

impl Rvalue {
    pub fn error(value: InterfaceValue) -> Self {
        Self::interface(InterfaceTypeId::ERROR, value)
    }

    pub fn nullable_error(value: NullableInterfaceValue) -> Self {
        Self::nullable_interface(InterfaceTypeId::ERROR, value)
    }

    pub fn interface(interface: InterfaceTypeId, value: InterfaceValue) -> Self {
        Self::Interface(InterfaceExpression { interface, value })
    }

    pub fn nullable_interface(interface: InterfaceTypeId, value: NullableInterfaceValue) -> Self {
        Self::NullableInterface(NullableInterfaceExpression { interface, value })
    }

    pub const fn ty(&self) -> Type {
        match self {
            Self::Value(value) => Type::Scalar(value.ty()),
            Self::String(_) => Type::String,
            Self::Region(value) => Type::Region(value.kind()),
            Self::NullableRegion(value) => Type::NullableRegion(value.kind()),
            Self::Mixed(_) => Type::Mixed,
            Self::NullableScalar(value) => Type::NullableScalar(value.ty()),
            Self::NullableString(_) => Type::NullableString,
            Self::NullableMixed(_) => Type::NullableMixed,
            Self::Interface(value) => Type::Interface(value.interface),
            Self::NullableInterface(value) => Type::NullableInterface(value.interface),
            Self::Class(value) => Type::Class(value.class()),
            Self::NullableClass(value) => Type::NullableClass(value.class()),
            Self::SharedReference(value) => Type::SharedReference(value.payload()),
            Self::WeakReference(value) => Type::WeakReference(value.payload()),
            Self::NullableSharedReference(value) => Type::NullableSharedReference(value.payload()),
            Self::NullableWeakReference(value) => Type::NullableWeakReference(value.payload()),
            Self::WritableSharedReference(value) => Type::WritableSharedReference(value.payload()),
            Self::WritableWeakReference(value) => Type::WritableWeakReference(value.payload()),
            Self::NullableWritableSharedReference(value) => {
                Type::NullableWritableSharedReference(value.payload())
            }
            Self::NullableWritableWeakReference(value) => {
                Type::NullableWritableWeakReference(value.payload())
            }
            Self::SharedReferenceAccess(value) => value.ty(),
            Self::NullableSharedReferenceAccess(value) => value.ty(),
            Self::Collection(value) => Type::Collection(value.collection()),
            Self::NullableCollection(value) => Type::NullableCollection(value.collection()),
            Self::PayloadEnum(value) => Type::PayloadEnum(value.ty()),
            Self::NullablePayloadEnum(value) => Type::NullablePayloadEnum(value.ty()),
            Self::Function(value) => Type::Function(value.function_type()),
            Self::NullableFunction(value) => Type::NullableFunction(value.function_type()),
            Self::ForeignAggregate(value) => Type::ForeignAggregate(value.ty()),
            Self::NullableForeignAggregate(value) => Type::NullableForeignAggregate(value.ty()),
        }
    }

    pub const fn owned_temporary_class(&self) -> Option<ClassId> {
        match self {
            Self::Class(value) => value.owned_temporary_class(),
            Self::NullableClass(value) => value.owned_temporary_class(),
            Self::Collection(_)
            | Self::NullableCollection(_)
            | Self::Function(_)
            | Self::NullableFunction(_) => None,
            Self::Region(_)
            | Self::NullableRegion(_)
            | Self::Value(_)
            | Self::String(_)
            | Self::Mixed(_)
            | Self::NullableScalar(_)
            | Self::NullableMixed(_)
            | Self::Interface(InterfaceExpression { .. })
            | Self::NullableInterface(NullableInterfaceExpression { .. })
            | Self::NullableString(_)
            | Self::SharedReference(_)
            | Self::WeakReference(_)
            | Self::NullableSharedReference(_)
            | Self::NullableWeakReference(_)
            | Self::WritableSharedReference(_)
            | Self::WritableWeakReference(_)
            | Self::NullableWritableSharedReference(_)
            | Self::NullableWritableWeakReference(_)
            | Self::SharedReferenceAccess(_)
            | Self::NullableSharedReferenceAccess(_)
            | Self::PayloadEnum(_)
            | Self::NullablePayloadEnum(_)
            | Self::ForeignAggregate(_)
            | Self::NullableForeignAggregate(_) => None,
        }
    }

    pub const fn owned_temporary_collection(&self) -> Option<CollectionTypeId> {
        match self {
            Self::Collection(value) => value.owned_temporary_collection(),
            Self::NullableCollection(value) => value.owned_temporary_collection(),
            Self::Region(_)
            | Self::NullableRegion(_)
            | Self::Value(_)
            | Self::String(_)
            | Self::Mixed(_)
            | Self::NullableScalar(_)
            | Self::NullableString(_)
            | Self::NullableMixed(_)
            | Self::Interface(InterfaceExpression { .. })
            | Self::NullableInterface(NullableInterfaceExpression { .. })
            | Self::Class(_)
            | Self::NullableClass(_)
            | Self::SharedReference(_)
            | Self::WeakReference(_)
            | Self::NullableSharedReference(_)
            | Self::NullableWeakReference(_)
            | Self::WritableSharedReference(_)
            | Self::WritableWeakReference(_)
            | Self::NullableWritableSharedReference(_)
            | Self::NullableWritableWeakReference(_)
            | Self::SharedReferenceAccess(_)
            | Self::NullableSharedReferenceAccess(_)
            | Self::PayloadEnum(_)
            | Self::NullablePayloadEnum(_)
            | Self::ForeignAggregate(_)
            | Self::NullableForeignAggregate(_)
            | Self::Function(_)
            | Self::NullableFunction(_) => None,
        }
    }

    pub fn owned_temporary_shared(&self) -> Option<OwnedSharedTemporary> {
        match self {
            Self::SharedReference(value) => value.owned_temporary(),
            Self::WeakReference(value) => value.owned_temporary(),
            Self::NullableSharedReference(value) => value.owned_temporary(),
            Self::NullableWeakReference(value) => value.owned_temporary(),
            Self::WritableSharedReference(value) => {
                if value.owned_temporary() {
                    Some(OwnedSharedTemporary::WritableStrong)
                } else {
                    None
                }
            }
            Self::WritableWeakReference(value) => {
                if value.owned_temporary() {
                    Some(OwnedSharedTemporary::WritableWeak)
                } else {
                    None
                }
            }
            Self::NullableWritableSharedReference(value) => value
                .owned_temporary()
                .then_some(OwnedSharedTemporary::WritableStrong),
            Self::NullableWritableWeakReference(value) => value
                .owned_temporary()
                .then_some(OwnedSharedTemporary::WritableWeak),
            Self::SharedReferenceAccess(value) => {
                value.owned_temporary().then_some(if value.writable() {
                    OwnedSharedTemporary::WritableAccess
                } else {
                    OwnedSharedTemporary::ReadonlyAccess
                })
            }
            Self::NullableSharedReferenceAccess(value) => {
                value.owned_temporary().then_some(if value.writable() {
                    OwnedSharedTemporary::WritableAccess
                } else {
                    OwnedSharedTemporary::ReadonlyAccess
                })
            }
            Self::Region(_)
            | Self::NullableRegion(_)
            | Self::Value(_)
            | Self::String(_)
            | Self::Mixed(_)
            | Self::NullableScalar(_)
            | Self::NullableString(_)
            | Self::NullableMixed(_)
            | Self::Interface(InterfaceExpression { .. })
            | Self::NullableInterface(NullableInterfaceExpression { .. })
            | Self::Class(_)
            | Self::NullableClass(_)
            | Self::Collection(_)
            | Self::NullableCollection(_)
            | Self::PayloadEnum(_)
            | Self::NullablePayloadEnum(_)
            | Self::ForeignAggregate(_)
            | Self::NullableForeignAggregate(_)
            | Self::Function(_)
            | Self::NullableFunction(_) => None,
        }
    }

    pub const fn owned_temporary_payload_enum(&self) -> Option<(PayloadEnumType, bool)> {
        match self {
            Self::PayloadEnum(value) if value.owned_temporary() => Some((value.ty(), false)),
            Self::NullablePayloadEnum(value) if value.owned_temporary() => Some((value.ty(), true)),
            _ => None,
        }
    }

    pub const fn borrows_class_value(&self) -> bool {
        match self {
            Self::Class(value) => value.borrows_class_value(),
            Self::NullableClass(value) => value.borrows_class_value(),
            Self::Region(_)
            | Self::NullableRegion(_)
            | Self::Value(_)
            | Self::String(_)
            | Self::Mixed(_)
            | Self::NullableScalar(_)
            | Self::NullableString(_)
            | Self::NullableMixed(_)
            | Self::Interface(InterfaceExpression { .. })
            | Self::NullableInterface(NullableInterfaceExpression { .. })
            | Self::Collection(_)
            | Self::NullableCollection(_)
            | Self::SharedReference(_)
            | Self::WeakReference(_)
            | Self::NullableSharedReference(_)
            | Self::NullableWeakReference(_)
            | Self::WritableSharedReference(_)
            | Self::WritableWeakReference(_)
            | Self::NullableWritableSharedReference(_)
            | Self::NullableWritableWeakReference(_)
            | Self::SharedReferenceAccess(_)
            | Self::NullableSharedReferenceAccess(_)
            | Self::PayloadEnum(_)
            | Self::NullablePayloadEnum(_)
            | Self::ForeignAggregate(_)
            | Self::NullableForeignAggregate(_)
            | Self::Function(_)
            | Self::NullableFunction(_) => false,
        }
    }

    pub fn borrows_move_value(&self) -> bool {
        if self.is_null_value() {
            return false;
        }
        match self {
            Self::Region(value) => value.borrows_descriptor(),
            Self::NullableRegion(value) => value.borrows_descriptor(),
            Self::Class(value) => value.borrows_class_value(),
            Self::NullableClass(value) => value.borrows_class_value(),
            Self::Collection(value) => value.owned_temporary_collection().is_none(),
            Self::NullableCollection(value) => value.owned_temporary_collection().is_none(),
            Self::SharedReference(_)
            | Self::WeakReference(_)
            | Self::NullableSharedReference(_)
            | Self::NullableWeakReference(_)
            | Self::WritableSharedReference(_)
            | Self::WritableWeakReference(_)
            | Self::NullableWritableSharedReference(_)
            | Self::NullableWritableWeakReference(_)
            | Self::SharedReferenceAccess(_)
            | Self::NullableSharedReferenceAccess(_) => self.owned_temporary_shared().is_none(),
            Self::Mixed(value) => value.ownership() == MixedOwnership::None,
            Self::NullableMixed(value) => value.ownership() == MixedOwnership::None,
            Self::Interface(InterfaceExpression { value, .. }) => value.is_borrowed(),
            Self::NullableInterface(NullableInterfaceExpression { value, .. }) => {
                value.is_borrowed()
            }
            Self::PayloadEnum(value) => !value.owned_temporary(),
            Self::NullablePayloadEnum(value) => !value.owned_temporary(),
            Self::Function(value) => function_expression_is_borrowed(value),
            Self::NullableFunction(value) => nullable_function_expression_is_borrowed(value),
            Self::Value(ValueExpression::Inline(value)) => {
                value.ty().requires_owned_cleanup() && !value.owned_temporary()
            }
            Self::NullableScalar(value) => {
                matches!(value.ty(), ScalarType::Inline(ty) if ty.requires_owned_cleanup())
                    && !value.owned_inline_temporary()
            }
            Self::Value(_)
            | Self::String(_)
            | Self::NullableString(_)
            | Self::ForeignAggregate(_)
            | Self::NullableForeignAggregate(_) => false,
        }
    }

    pub const fn is_null_value(&self) -> bool {
        if let Self::NullableClass(value) = self {
            return matches!(value.without_upcasts(), NullableClassExpression::Null(_));
        }
        matches!(
            self,
            Self::NullableScalar(NullableScalarExpression::Null(_))
                | Self::NullableRegion(NullableRegionExpression::Null { .. })
                | Self::NullableCollection(NullableCollectionExpression::Null(_))
                | Self::NullableSharedReference(NullableSharedReferenceExpression::Null(_))
                | Self::NullableWeakReference(NullableWeakReferenceExpression::Null(_))
                | Self::NullableWritableSharedReference(
                    NullableWritableSharedReferenceExpression::Null(_)
                )
                | Self::NullableWritableWeakReference(
                    NullableWritableWeakReferenceExpression::Null(_)
                )
                | Self::NullableSharedReferenceAccess(
                    NullableSharedReferenceAccessExpression::Null { .. }
                )
                | Self::NullableMixed(NullableMixedExpression::Null)
                | Self::Mixed(MixedExpression::Null)
                | Self::NullableMixed(NullableMixedExpression::Mixed(MixedExpression::Null))
                | Self::NullableInterface(NullableInterfaceExpression {
                    value: NullableInterfaceValue::Null,
                    ..
                })
                | Self::NullablePayloadEnum(NullablePayloadEnumExpression::Null(_))
                | Self::NullableFunction(NullableFunctionExpression::Null { .. })
        )
    }

    pub const fn transferred_owned_local(&self) -> Option<LocalId> {
        match self {
            Self::Class(value) => match value.without_upcasts() {
                ClassExpression::Local {
                    local,
                    transfer: true,
                    ..
                }
                | ClassExpression::InterfacePayload {
                    local,
                    transfer: true,
                    ..
                } => Some(*local),
                _ => None,
            },
            Self::NullableClass(value) => match value.without_upcasts() {
                NullableClassExpression::Local {
                    local,
                    transfer: true,
                    ..
                } => Some(*local),
                _ => None,
            },
            Self::Value(ValueExpression::Inline(InlineValueExpression::InterfaceReceiver {
                receiver,
                transfer: true,
                ..
            })) => Some(*receiver),
            Self::Value(ValueExpression::Inline(InlineValueExpression::Use {
                operand: Operand::Local(local) | Operand::NullablePayload(local),
                mode: InlineValueUseMode::TransferOwnedCopy,
                ..
            })) => Some(*local),
            Self::NullableScalar(NullableScalarExpression::InlineClaim {
                value,
                mode: InlineValueUseMode::TransferOwnedCopy,
                ..
            }) => match &**value {
                NullableScalarExpression::Local { local, .. } => Some(*local),
                _ => None,
            },
            Self::Region(RegionExpression::Local {
                local,
                transfer: true,
                ..
            })
            | Self::NullableRegion(NullableRegionExpression::Local {
                local,
                transfer: true,
                ..
            }) => Some(*local),
            Self::Region(RegionExpression::AssumePresent { value, .. }) => match &**value {
                NullableRegionExpression::Local {
                    local,
                    transfer: true,
                    ..
                } => Some(*local),
                _ => None,
            },
            Self::NullableRegion(NullableRegionExpression::Present(value)) => match value {
                RegionExpression::Local {
                    local,
                    transfer: true,
                    ..
                } => Some(*local),
                _ => None,
            },
            Self::Collection(CollectionExpression::FinishConstruction { source, .. }) => {
                Some(*source)
            }
            Self::Interface(value) => value.value.transferred_owned_local(),
            Self::NullableInterface(value) => value.value.transferred_owned_local(),
            Self::Mixed(MixedExpression::Local {
                local,
                transfer: true,
            })
            | Self::NullableMixed(NullableMixedExpression::Local {
                local,
                transfer: true,
            })
            | Self::Collection(CollectionExpression::Local {
                local,
                transfer: true,
                ..
            })
            | Self::NullableCollection(NullableCollectionExpression::Local {
                local,
                transfer: true,
                ..
            }) => Some(*local),
            Self::SharedReference(SharedReferenceExpression::Local {
                local,
                transfer: true,
                ..
            })
            | Self::SharedReference(SharedReferenceExpression::NullableLocalAssumeNonNull {
                local,
                transfer: true,
                ..
            })
            | Self::WeakReference(WeakReferenceExpression::Local {
                local,
                transfer: true,
                ..
            })
            | Self::NullableSharedReference(NullableSharedReferenceExpression::Local {
                local,
                transfer: true,
                ..
            })
            | Self::NullableWeakReference(NullableWeakReferenceExpression::Local {
                local,
                transfer: true,
                ..
            })
            | Self::WritableSharedReference(WritableSharedReferenceExpression::Local {
                local,
                transfer: true,
                ..
            })
            | Self::WritableSharedReference(
                WritableSharedReferenceExpression::NullableLocalAssumeNonNull {
                    local,
                    transfer: true,
                    ..
                },
            )
            | Self::WritableWeakReference(WritableWeakReferenceExpression::Local {
                local,
                transfer: true,
                ..
            })
            | Self::NullableWritableSharedReference(
                NullableWritableSharedReferenceExpression::Local {
                    local,
                    transfer: true,
                    ..
                },
            )
            | Self::NullableWritableWeakReference(
                NullableWritableWeakReferenceExpression::Local {
                    local,
                    transfer: true,
                    ..
                },
            )
            | Self::SharedReferenceAccess(SharedReferenceAccessExpression::Local {
                local,
                transfer: true,
                ..
            })
            | Self::NullableSharedReferenceAccess(
                NullableSharedReferenceAccessExpression::Local {
                    local,
                    transfer: true,
                    ..
                },
            ) => Some(*local),
            Self::PayloadEnum(PayloadEnumExpression::Use {
                place:
                    PayloadEnumPlace::Local(local) | PayloadEnumPlace::NullableLocalAssumeNonNull(local),
                mode: PayloadEnumUseMode::Move | PayloadEnumUseMode::TransferOwnedCopy,
                ..
            })
            | Self::NullablePayloadEnum(NullablePayloadEnumExpression::Use {
                place:
                    PayloadEnumPlace::Local(local) | PayloadEnumPlace::NullableLocalAssumeNonNull(local),
                mode: PayloadEnumUseMode::Move | PayloadEnumUseMode::TransferOwnedCopy,
                ..
            }) => Some(*local),
            Self::Function(FunctionExpression::Local {
                local,
                transfer: true,
                ..
            })
            | Self::NullableFunction(NullableFunctionExpression::Local {
                local,
                transfer: true,
                ..
            }) => Some(*local),
            Self::Region(_)
            | Self::NullableRegion(_)
            | Self::Value(_)
            | Self::String(_)
            | Self::Mixed(_)
            | Self::NullableScalar(_)
            | Self::NullableString(_)
            | Self::NullableMixed(_)
            | Self::Collection(_)
            | Self::NullableCollection(_)
            | Self::SharedReference(_)
            | Self::WeakReference(_)
            | Self::NullableSharedReference(_)
            | Self::NullableWeakReference(_)
            | Self::WritableSharedReference(_)
            | Self::WritableWeakReference(_)
            | Self::NullableWritableSharedReference(_)
            | Self::NullableWritableWeakReference(_)
            | Self::SharedReferenceAccess(_)
            | Self::NullableSharedReferenceAccess(_)
            | Self::PayloadEnum(_)
            | Self::NullablePayloadEnum(_)
            | Self::ForeignAggregate(_)
            | Self::NullableForeignAggregate(_)
            | Self::Function(_)
            | Self::NullableFunction(_) => None,
        }
    }

    /// The property this value reads where it is stored, seen through
    /// nullable and upcast views of the property's value.
    pub fn property_place(&self) -> Option<(LocalId, PropertyId)> {
        fn class(value: &ClassExpression) -> Option<(LocalId, PropertyId)> {
            match value {
                ClassExpression::Property {
                    object, property, ..
                } => Some((*object, *property)),
                ClassExpression::Upcast { value, .. } => class(value),
                _ => None,
            }
        }
        fn interface(value: &InterfaceValue) -> Option<(LocalId, PropertyId)> {
            match value {
                InterfaceValue::Property {
                    object,
                    property,
                    transfer: false,
                } => Some((*object, *property)),
                InterfaceValue::Upcast { source, .. } => interface(&source.value),
                InterfaceValue::FromClass { object, .. } => class(object),
                InterfaceValue::FromValue { value, .. } => value.property_place(),
                _ => None,
            }
        }
        match self {
            Self::Value(value) | Self::NullableScalar(NullableScalarExpression::Value(value)) => {
                match value {
                    ValueExpression::Integer(IntegerExpression::Use { operand, .. })
                    | ValueExpression::Float(FloatExpression::Use { operand, .. })
                    | ValueExpression::Bool(BoolExpression::Use { operand })
                    | ValueExpression::Enum(EnumExpression::Use { operand, .. })
                    | ValueExpression::Inline(InlineValueExpression::Use { operand, .. }) => {
                        match operand {
                            Operand::Property { object, property } => Some((*object, *property)),
                            _ => None,
                        }
                    }
                    _ => None,
                }
            }
            Self::Class(value) | Self::NullableClass(NullableClassExpression::Class(value)) => {
                class(value)
            }
            Self::NullableClass(NullableClassExpression::Upcast { value, .. }) => {
                Self::NullableClass((**value).clone()).property_place()
            }
            Self::Interface(value) => interface(&value.value),
            Self::NullableInterface(value) => match &value.value {
                NullableInterfaceValue::Present(value) => interface(value),
                NullableInterfaceValue::Property {
                    object,
                    property,
                    transfer: false,
                } => Some((*object, *property)),
                _ => None,
            },
            Self::PayloadEnum(PayloadEnumExpression::Use { place, .. })
            | Self::NullablePayloadEnum(NullablePayloadEnumExpression::Use { place, .. })
            | Self::NullablePayloadEnum(NullablePayloadEnumExpression::Value(
                PayloadEnumExpression::Use { place, .. },
            )) => match place {
                PayloadEnumPlace::Property { object, property } => Some((*object, *property)),
                _ => None,
            },
            Self::NullableClass(NullableClassExpression::Property {
                object, property, ..
            })
            | Self::Collection(CollectionExpression::Property {
                object, property, ..
            })
            | Self::NullableCollection(NullableCollectionExpression::Property {
                object,
                property,
                ..
            })
            | Self::NullableCollection(NullableCollectionExpression::Collection(
                CollectionExpression::Property {
                    object, property, ..
                },
            ))
            | Self::Mixed(MixedExpression::Property { object, property })
            | Self::NullableMixed(NullableMixedExpression::Property { object, property })
            | Self::NullableMixed(NullableMixedExpression::Mixed(MixedExpression::Property {
                object,
                property,
            }))
            | Self::Function(FunctionExpression::Property {
                object, property, ..
            })
            | Self::NullableFunction(NullableFunctionExpression::Property {
                object,
                property,
                ..
            })
            | Self::NullableFunction(NullableFunctionExpression::Present(
                FunctionExpression::Property {
                    object, property, ..
                },
            ))
            | Self::String(StringExpression::Property { object, property })
            | Self::NullableString(NullableStringExpression::Property { object, property })
            | Self::NullableString(NullableStringExpression::String(
                StringExpression::Property { object, property },
            ))
            | Self::NullableScalar(NullableScalarExpression::Property {
                object, property, ..
            }) => Some((*object, *property)),
            _ => None,
        }
    }

    /// The borrow a call this value is returns, when it returns one.
    pub fn returned_borrow(&self) -> Option<ReturnBorrow> {
        match self {
            Self::Function(FunctionExpression::Call { return_borrow, .. })
            | Self::NullableFunction(NullableFunctionExpression::Call { return_borrow, .. })
            | Self::Interface(InterfaceExpression {
                value: InterfaceValue::Call { return_borrow, .. },
                ..
            })
            | Self::NullableInterface(NullableInterfaceExpression {
                value: NullableInterfaceValue::Call { return_borrow, .. },
                ..
            })
            | Self::PayloadEnum(PayloadEnumExpression::Call { return_borrow, .. })
            | Self::NullablePayloadEnum(NullablePayloadEnumExpression::Call {
                return_borrow,
                ..
            })
            | Self::SharedReference(SharedReferenceExpression::Call { return_borrow, .. })
            | Self::WeakReference(WeakReferenceExpression::Call { return_borrow, .. })
            | Self::NullableSharedReference(NullableSharedReferenceExpression::Call {
                return_borrow,
                ..
            })
            | Self::NullableWeakReference(NullableWeakReferenceExpression::Call {
                return_borrow,
                ..
            })
            | Self::WritableSharedReference(WritableSharedReferenceExpression::Call {
                return_borrow,
                ..
            })
            | Self::WritableWeakReference(WritableWeakReferenceExpression::Call {
                return_borrow,
                ..
            })
            | Self::NullableWritableSharedReference(
                NullableWritableSharedReferenceExpression::Call { return_borrow, .. },
            )
            | Self::NullableWritableWeakReference(
                NullableWritableWeakReferenceExpression::Call { return_borrow, .. },
            )
            | Self::SharedReferenceAccess(SharedReferenceAccessExpression::Call {
                return_borrow,
                ..
            })
            | Self::NullableSharedReferenceAccess(
                NullableSharedReferenceAccessExpression::Call { return_borrow, .. },
            )
            | Self::Region(RegionExpression::Call { return_borrow, .. })
            | Self::NullableRegion(NullableRegionExpression::Call { return_borrow, .. })
            | Self::Collection(CollectionExpression::Call { return_borrow, .. })
            | Self::NullableCollection(NullableCollectionExpression::Call {
                return_borrow, ..
            })
            | Self::NullableCollection(NullableCollectionExpression::Collection(
                CollectionExpression::Call { return_borrow, .. },
            ))
            | Self::Mixed(MixedExpression::Call { return_borrow, .. })
            | Self::NullableMixed(NullableMixedExpression::Call { return_borrow, .. })
            | Self::Class(ClassExpression::Call { return_borrow, .. })
            | Self::NullableClass(NullableClassExpression::Call { return_borrow, .. })
            | Self::NullableClass(NullableClassExpression::Class(ClassExpression::Call {
                return_borrow,
                ..
            })) => *return_borrow,
            _ => None,
        }
    }

    /// The collection element this value reads where it is stored, seen
    /// through nullable and upcast views of the element. A writable argument
    /// that reads an element lends the element's slot, as a local or a
    /// property lends its own.
    pub fn collection_element_place(&self) -> Option<ElementPlace<'_>> {
        match self {
            Self::Value(value) | Self::NullableScalar(NullableScalarExpression::Value(value)) => {
                ElementPlace::of_value(value)
            }
            Self::String(value) | Self::NullableString(NullableStringExpression::String(value)) => {
                match value {
                    StringExpression::CollectionIndex {
                        index_span,
                        collection,
                        index,
                        positional,
                        remove: false,
                    } => ElementPlace::new(*collection, index, *positional, *index_span),
                    _ => None,
                }
            }
            Self::Region(value)
            | Self::NullableRegion(NullableRegionExpression::Present(value)) => match value {
                RegionExpression::CollectionIndex {
                    index_span,
                    collection,
                    index,
                    positional,
                    remove: false,
                    ..
                } => ElementPlace::new(*collection, index, *positional, *index_span),
                _ => None,
            },
            Self::Mixed(value) | Self::NullableMixed(NullableMixedExpression::Mixed(value)) => {
                match value {
                    MixedExpression::CollectionIndex {
                        index_span,
                        collection,
                        index,
                        positional,
                        transfer: false,
                        remove: false,
                    } => ElementPlace::new(*collection, index, *positional, *index_span),
                    _ => None,
                }
            }
            Self::Class(value) | Self::NullableClass(NullableClassExpression::Class(value)) => {
                ElementPlace::of_class(value)
            }
            Self::NullableClass(NullableClassExpression::Upcast { value, .. }) => {
                match value.as_ref() {
                    NullableClassExpression::Class(value) => ElementPlace::of_class(value),
                    _ => None,
                }
            }
            Self::Collection(value)
            | Self::NullableCollection(NullableCollectionExpression::Collection(value)) => {
                match value {
                    CollectionExpression::Index {
                        source,
                        index,
                        positional,
                        index_span,
                        transfer: false,
                        ..
                    } => ElementPlace::new(*source, index, *positional, *index_span),
                    _ => None,
                }
            }
            Self::Function(value)
            | Self::NullableFunction(NullableFunctionExpression::Present(value)) => match value {
                FunctionExpression::CollectionIndex {
                    index_span,
                    collection,
                    index,
                    positional,
                    remove: false,
                    ..
                } => ElementPlace::new(*collection, index, *positional, *index_span),
                _ => None,
            },
            Self::Interface(value) => ElementPlace::of_interface(&value.value),
            Self::NullableInterface(value) => match &value.value {
                NullableInterfaceValue::Present(value) => ElementPlace::of_interface(value),
                NullableInterfaceValue::CollectionIndex {
                    index_span,
                    collection,
                    index,
                    positional,
                    remove: false,
                } => ElementPlace::new(*collection, index, *positional, *index_span),
                _ => None,
            },
            Self::PayloadEnum(PayloadEnumExpression::Use { place, .. })
            | Self::NullablePayloadEnum(NullablePayloadEnumExpression::Use { place, .. })
            | Self::NullablePayloadEnum(NullablePayloadEnumExpression::Value(
                PayloadEnumExpression::Use { place, .. },
            )) => match place {
                PayloadEnumPlace::CollectionIndex {
                    index_span,
                    collection,
                    index,
                    positional,
                    remove: false,
                } => ElementPlace::new(*collection, index, *positional, *index_span),
                _ => None,
            },
            Self::NullableRegion(NullableRegionExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove: false,
                ..
            })
            | Self::NullableMixed(NullableMixedExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                transfer: false,
                remove: false,
            })
            | Self::NullableCollection(NullableCollectionExpression::Index {
                source: collection,
                index,
                positional,
                index_span,
                transfer: false,
                ..
            })
            | Self::NullableFunction(NullableFunctionExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove: false,
                ..
            })
            | Self::SharedReference(SharedReferenceExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove: false,
                ..
            })
            | Self::WeakReference(WeakReferenceExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove: false,
                ..
            })
            | Self::NullableSharedReference(NullableSharedReferenceExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove: false,
                ..
            })
            | Self::NullableWeakReference(NullableWeakReferenceExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove: false,
                ..
            })
            | Self::WritableSharedReference(WritableSharedReferenceExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove: false,
                ..
            })
            | Self::WritableWeakReference(WritableWeakReferenceExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove: false,
                ..
            })
            | Self::SharedReferenceAccess(SharedReferenceAccessExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove: false,
                ..
            })
            | Self::NullableSharedReferenceAccess(
                NullableSharedReferenceAccessExpression::CollectionIndex {
                    index_span,
                    collection,
                    index,
                    positional,
                    remove: false,
                    ..
                },
            ) => ElementPlace::new(*collection, index, *positional, *index_span),
            Self::NullableScalar(NullableScalarExpression::DictionaryGet {
                index_span,
                collection,
                key,
                access: NullableCollectionAccess::Index,
                ..
            })
            | Self::NullableString(NullableStringExpression::DictionaryGet {
                index_span,
                collection,
                key,
                access: NullableCollectionAccess::Index,
            })
            | Self::NullableClass(NullableClassExpression::DictionaryGet {
                index_span,
                collection,
                key,
                access: NullableCollectionAccess::Index,
                ..
            })
            | Self::NullableFunction(NullableFunctionExpression::DictionaryGet {
                index_span,
                collection,
                key,
                access: NullableCollectionAccess::Index,
                ..
            }) => ElementPlace::new(*collection, key, false, *index_span),
            _ => None,
        }
    }

    /// Returns the source local only when this value is a direct read of one
    /// place. Writable call arguments use this identity to transport the place,
    /// rather than a detached value snapshot, across the callable ABI. A
    /// narrowed nullable payload re-wrapped as nullable still has its local's
    /// exact type and storage; `direct_borrow_home_place` resolves the same home.
    pub fn direct_place_local(&self) -> Option<LocalId> {
        let operand_local = |operand: &Operand| match operand {
            Operand::Local(local) | Operand::NullablePayload(local) => Some(*local),
            _ => None,
        };
        match self {
            Self::Class(value) => match value.without_upcasts() {
                ClassExpression::Local { local, .. }
                | ClassExpression::NullableLocalAssumeNonNull { local, .. } => Some(*local),
                _ => None,
            },
            Self::NullableClass(value) => match value.without_upcasts() {
                NullableClassExpression::Local { local, .. } => Some(*local),
                _ => None,
            },
            Self::Value(
                ValueExpression::Integer(IntegerExpression::Use { operand, .. })
                | ValueExpression::Float(FloatExpression::Use { operand, .. })
                | ValueExpression::Bool(BoolExpression::Use { operand })
                | ValueExpression::Enum(EnumExpression::Use { operand, .. }),
            ) => operand_local(operand),
            Self::Value(ValueExpression::Inline(InlineValueExpression::Use {
                operand,
                mode: InlineValueUseMode::Borrow,
                ..
            })) => operand_local(operand),
            Self::NullableScalar(NullableScalarExpression::Value(
                ValueExpression::Integer(IntegerExpression::Use {
                    operand: Operand::NullablePayload(local),
                    ..
                })
                | ValueExpression::Float(FloatExpression::Use {
                    operand: Operand::NullablePayload(local),
                    ..
                })
                | ValueExpression::Bool(BoolExpression::Use {
                    operand: Operand::NullablePayload(local),
                })
                | ValueExpression::Enum(EnumExpression::Use {
                    operand: Operand::NullablePayload(local),
                    ..
                })
                | ValueExpression::Inline(InlineValueExpression::Use {
                    operand: Operand::NullablePayload(local),
                    mode: InlineValueUseMode::Borrow,
                    ..
                }),
            )) => Some(*local),
            Self::NullableScalar(NullableScalarExpression::InlineClaim {
                value,
                mode: InlineValueUseMode::Borrow,
                ..
            }) => match value.as_ref() {
                NullableScalarExpression::Local { local, .. } => Some(*local),
                _ => None,
            },
            Self::Region(RegionExpression::Local { local, .. })
            | Self::NullableRegion(NullableRegionExpression::Local { local, .. }) => Some(*local),
            Self::String(
                StringExpression::Local(local)
                | StringExpression::NullableLocalAssumeNonNull(local),
            )
            | Self::NullableString(NullableStringExpression::String(
                StringExpression::NullableLocalAssumeNonNull(local),
            ))
            | Self::NullableString(NullableStringExpression::Local(local))
            | Self::NullableScalar(NullableScalarExpression::Local { local, .. })
            | Self::Mixed(MixedExpression::Local { local, .. })
            | Self::NullableMixed(NullableMixedExpression::Local { local, .. })
            | Self::Interface(InterfaceExpression {
                value:
                    InterfaceValue::Local { local, .. }
                    | InterfaceValue::NullableLocalAssumeNonNull { local, .. },
                ..
            })
            | Self::NullableInterface(NullableInterfaceExpression {
                value: NullableInterfaceValue::Local { local, .. },
                ..
            })
            | Self::Collection(CollectionExpression::Local { local, .. })
            | Self::NullableCollection(NullableCollectionExpression::Local { local, .. })
            | Self::Function(FunctionExpression::Local { local, .. })
            | Self::NullableFunction(NullableFunctionExpression::Local { local, .. })
            | Self::SharedReference(
                SharedReferenceExpression::Local { local, .. }
                | SharedReferenceExpression::NullableLocalAssumeNonNull { local, .. },
            )
            | Self::WeakReference(
                WeakReferenceExpression::Local { local, .. }
                | WeakReferenceExpression::NullableLocalAssumeNonNull { local, .. },
            )
            | Self::NullableSharedReference(NullableSharedReferenceExpression::Local {
                local,
                ..
            })
            | Self::NullableWeakReference(NullableWeakReferenceExpression::Local {
                local, ..
            })
            | Self::WritableSharedReference(
                WritableSharedReferenceExpression::Local { local, .. }
                | WritableSharedReferenceExpression::NullableLocalAssumeNonNull { local, .. },
            )
            | Self::WritableWeakReference(WritableWeakReferenceExpression::Local {
                local, ..
            })
            | Self::NullableWritableSharedReference(
                NullableWritableSharedReferenceExpression::Local { local, .. },
            )
            | Self::NullableWritableWeakReference(
                NullableWritableWeakReferenceExpression::Local { local, .. },
            )
            | Self::SharedReferenceAccess(
                SharedReferenceAccessExpression::Local { local, .. }
                | SharedReferenceAccessExpression::NullableLocalAssumeNonNull { local, .. },
            )
            | Self::NullableSharedReferenceAccess(
                NullableSharedReferenceAccessExpression::Local { local, .. },
            ) => Some(*local),
            Self::PayloadEnum(PayloadEnumExpression::Use {
                place:
                    PayloadEnumPlace::Local(local) | PayloadEnumPlace::NullableLocalAssumeNonNull(local),
                ..
            })
            | Self::NullablePayloadEnum(NullablePayloadEnumExpression::Use {
                place:
                    PayloadEnumPlace::Local(local) | PayloadEnumPlace::NullableLocalAssumeNonNull(local),
                ..
            })
            | Self::ForeignAggregate(
                ForeignAggregateExpression::Local { local, .. }
                | ForeignAggregateExpression::NullableLocalAssumeNonNull { local, .. },
            )
            | Self::NullableForeignAggregate(NullableForeignAggregateExpression::Local {
                local,
                ..
            }) => Some(*local),
            _ => None,
        }
    }

    pub const fn mixed_ownership(&self) -> MixedOwnership {
        match self {
            Self::Mixed(value) => value.ownership(),
            Self::NullableMixed(value) => value.ownership(),
            Self::Region(_)
            | Self::NullableRegion(_)
            | Self::Value(_)
            | Self::String(_)
            | Self::NullableScalar(_)
            | Self::NullableString(_)
            | Self::Interface(InterfaceExpression { .. })
            | Self::NullableInterface(NullableInterfaceExpression { .. })
            | Self::Class(_)
            | Self::NullableClass(_)
            | Self::Collection(_)
            | Self::NullableCollection(_)
            | Self::SharedReference(_)
            | Self::WeakReference(_)
            | Self::NullableSharedReference(_)
            | Self::NullableWeakReference(_)
            | Self::WritableSharedReference(_)
            | Self::WritableWeakReference(_)
            | Self::NullableWritableSharedReference(_)
            | Self::NullableWritableWeakReference(_)
            | Self::SharedReferenceAccess(_)
            | Self::NullableSharedReferenceAccess(_)
            | Self::PayloadEnum(_)
            | Self::NullablePayloadEnum(_)
            | Self::ForeignAggregate(_)
            | Self::NullableForeignAggregate(_)
            | Self::Function(_)
            | Self::NullableFunction(_) => MixedOwnership::None,
        }
    }
}

pub(crate) fn function_expression_is_borrowed(value: &FunctionExpression) -> bool {
    match value {
        FunctionExpression::Create { .. } => false,
        FunctionExpression::Call {
            function_type,
            return_borrow,
            ..
        } => Type::Function(*function_type).borrows_returned_value(*return_borrow),
        FunctionExpression::Local { transfer, .. } => !transfer,
        FunctionExpression::Property { .. } => true,
        FunctionExpression::CollectionIndex { remove, .. } => !remove,
        FunctionExpression::MixedPayload { transfer, .. } => !transfer,
        FunctionExpression::AssumePresent { value, .. } => {
            nullable_function_expression_is_borrowed(value)
        }
    }
}

pub(crate) fn nullable_function_expression_is_borrowed(value: &NullableFunctionExpression) -> bool {
    match value {
        NullableFunctionExpression::Null { .. } => false,
        NullableFunctionExpression::Call {
            function_type,
            return_borrow,
            ..
        } => Type::NullableFunction(*function_type).borrows_returned_value(*return_borrow),
        NullableFunctionExpression::Present(value) => function_expression_is_borrowed(value),
        NullableFunctionExpression::Local { transfer, .. } => !transfer,
        NullableFunctionExpression::Property { .. } => true,
        NullableFunctionExpression::DictionaryGet { access, .. } => !access.removes_element(),
        NullableFunctionExpression::CollectionIndex { remove, .. } => !remove,
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct InterfaceExpression {
    pub interface: InterfaceTypeId,
    pub value: InterfaceValue,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct NullableInterfaceExpression {
    pub interface: InterfaceTypeId,
    pub value: NullableInterfaceValue,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum InterfaceValue {
    SharedPayload {
        local: LocalId,
    },
    NarrowedLocal {
        local: LocalId,
        interface: InterfaceTypeId,
        transfer: bool,
    },
    Upcast {
        source: Box<InterfaceExpression>,
        interface: InterfaceTypeId,
    },
    Local {
        local: LocalId,
        transfer: bool,
    },
    NullableLocalAssumeNonNull {
        local: LocalId,
        transfer: bool,
    },
    FromClass {
        object: Box<ClassExpression>,
        vtable: InterfaceVtableId,
    },
    FromNullableClass {
        object: Box<NullableClassExpression>,
        vtable: InterfaceVtableId,
    },
    FromValue {
        value: Box<Rvalue>,
        vtable: InterfaceVtableId,
    },
    NewCollectionIterator {
        source: LocalId,
        vtable: InterfaceVtableId,
    },
    Property {
        object: LocalId,
        property: PropertyId,
        transfer: bool,
    },
    Call {
        function: FunctionId,
        args: Vec<Rvalue>,
        return_borrow: Option<ReturnBorrow>,
        span: Span,
    },
    CollectionIndex {
        index_span: Span,
        collection: LocalId,
        index: Box<Rvalue>,
        positional: bool,
        remove: bool,
    },
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableInterfaceValue {
    SharedPayload {
        local: LocalId,
    },
    Upcast {
        source: Box<NullableInterfaceExpression>,
        interface: InterfaceTypeId,
    },
    Null,
    Present(InterfaceValue),
    Local {
        local: LocalId,
        transfer: bool,
    },
    Property {
        object: LocalId,
        property: PropertyId,
        transfer: bool,
    },
    Call {
        function: FunctionId,
        args: Vec<Rvalue>,
        return_borrow: Option<ReturnBorrow>,
        span: Span,
    },
    DictionaryGet {
        index_span: Span,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
    },
    CollectionIndex {
        index_span: Span,
        collection: LocalId,
        index: Box<Rvalue>,
        positional: bool,
        remove: bool,
    },
}

impl InterfaceValue {
    const fn transferred_owned_local(&self) -> Option<LocalId> {
        match self {
            Self::Upcast { source, .. } => source.value.transferred_owned_local(),
            Self::NarrowedLocal {
                local,
                transfer: true,
                ..
            } => Some(*local),
            Self::Local {
                local,
                transfer: true,
            }
            | Self::NullableLocalAssumeNonNull {
                local,
                transfer: true,
            } => Some(*local),
            Self::FromClass { object, .. } => match object.without_upcasts() {
                ClassExpression::Local {
                    local,
                    transfer: true,
                    ..
                }
                | ClassExpression::NullableLocalAssumeNonNull {
                    local,
                    transfer: true,
                    ..
                } => Some(*local),
                _ => None,
            },
            Self::FromNullableClass { object, .. } => match object.without_upcasts() {
                NullableClassExpression::Local {
                    local,
                    transfer: true,
                    ..
                } => Some(*local),
                _ => None,
            },
            Self::FromValue { value, .. } => value.transferred_owned_local(),
            _ => None,
        }
    }

    pub fn is_borrowed(&self) -> bool {
        match self {
            Self::SharedPayload { .. } => true,
            Self::Upcast { source, .. } => source.value.is_borrowed(),
            Self::NarrowedLocal { transfer, .. } => !transfer,
            Self::Local { transfer, .. }
            | Self::NullableLocalAssumeNonNull { transfer, .. }
            | Self::Property { transfer, .. } => !transfer,
            Self::CollectionIndex { remove, .. } => !remove,
            Self::Call { return_borrow, .. } => matches!(
                return_borrow,
                Some(ReturnBorrow {
                    kind: ReturnBorrowKind::Value,
                    ..
                })
            ),
            Self::FromClass { object, .. } => object.borrows_class_value(),
            Self::FromNullableClass { object, .. } => object.borrows_class_value(),
            Self::FromValue { value, .. } => value.borrows_move_value(),
            Self::NewCollectionIterator { .. } => false,
        }
    }
}

impl NullableInterfaceValue {
    const fn transferred_owned_local(&self) -> Option<LocalId> {
        match self {
            Self::Upcast { source, .. } => source.value.transferred_owned_local(),
            Self::Present(value) => value.transferred_owned_local(),
            Self::Local {
                local,
                transfer: true,
            } => Some(*local),
            _ => None,
        }
    }

    pub fn is_borrowed(&self) -> bool {
        match self {
            Self::SharedPayload { .. } => true,
            Self::Upcast { source, .. } => source.value.is_borrowed(),
            Self::Null => true,
            Self::Present(value) => value.is_borrowed(),
            Self::Local { transfer, .. } | Self::Property { transfer, .. } => !transfer,
            Self::Call { return_borrow, .. } => matches!(
                return_borrow,
                Some(ReturnBorrow {
                    kind: ReturnBorrowKind::Value,
                    ..
                })
            ),
            Self::DictionaryGet { access, .. } => !access.removes_element(),
            Self::CollectionIndex { remove, .. } => !remove,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum PayloadEnumUseMode {
    Borrow,
    Copy,
    Move,
    /// Private handoff of a synthetic owned Copy carrier, not a source move.
    TransferOwnedCopy,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum PayloadEnumPlace {
    Local(LocalId),
    NullableLocalAssumeNonNull(LocalId),
    Static(StaticId),
    Property {
        object: LocalId,
        property: PropertyId,
    },
    CollectionIndex {
        index_span: Span,
        collection: LocalId,
        index: Box<Rvalue>,
        positional: bool,
        remove: bool,
    },
    MixedPayload {
        mixed: LocalId,
    },
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum PayloadEnumExpression {
    Construct {
        ty: PayloadEnumType,
        case: EnumCaseId,
        fields: Vec<Rvalue>,
        span: Span,
    },
    Use {
        ty: PayloadEnumType,
        place: PayloadEnumPlace,
        mode: PayloadEnumUseMode,
    },
    Call {
        ty: PayloadEnumType,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    Coalesce {
        ty: PayloadEnumType,
        left: Box<NullablePayloadEnumExpression>,
        right: Box<PayloadEnumExpression>,
        mode: PayloadEnumUseMode,
    },
}

impl PayloadEnumExpression {
    pub const fn ty(&self) -> PayloadEnumType {
        match self {
            Self::Construct { ty, .. }
            | Self::Use { ty, .. }
            | Self::Call { ty, .. }
            | Self::Coalesce { ty, .. } => *ty,
        }
    }

    pub const fn use_mode(&self) -> Option<PayloadEnumUseMode> {
        match self {
            Self::Use { mode, .. } | Self::Coalesce { mode, .. } => Some(*mode),
            Self::Construct { .. } | Self::Call { .. } => None,
        }
    }

    pub const fn owned_temporary(&self) -> bool {
        match self {
            Self::Construct { .. } => true,
            Self::Call { return_borrow, .. } => !matches!(
                return_borrow,
                Some(ReturnBorrow {
                    kind: ReturnBorrowKind::Value,
                    ..
                })
            ),
            Self::Use { mode, .. } | Self::Coalesce { mode, .. } => {
                !matches!(mode, PayloadEnumUseMode::Borrow)
            }
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullablePayloadEnumExpression {
    Null(PayloadEnumType),
    Value(PayloadEnumExpression),
    Use {
        ty: PayloadEnumType,
        place: PayloadEnumPlace,
        mode: PayloadEnumUseMode,
    },
    Call {
        ty: PayloadEnumType,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    CollectionGet {
        index_span: Span,
        ty: PayloadEnumType,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
        stored_nullable: bool,
        mode: PayloadEnumUseMode,
    },
    Coalesce {
        ty: PayloadEnumType,
        left: Box<NullablePayloadEnumExpression>,
        right: Box<NullablePayloadEnumExpression>,
        mode: PayloadEnumUseMode,
    },
}

impl NullablePayloadEnumExpression {
    pub const fn ty(&self) -> PayloadEnumType {
        match self {
            Self::Null(ty)
            | Self::Use { ty, .. }
            | Self::Call { ty, .. }
            | Self::CollectionGet { ty, .. }
            | Self::Coalesce { ty, .. } => *ty,
            Self::Value(value) => value.ty(),
        }
    }

    pub const fn owned_temporary(&self) -> bool {
        match self {
            Self::Null(_) => false,
            Self::Value(value) => value.owned_temporary(),
            Self::Call { return_borrow, .. } => !matches!(
                return_borrow,
                Some(ReturnBorrow {
                    kind: ReturnBorrowKind::Value,
                    ..
                })
            ),
            Self::Use { mode, .. }
            | Self::CollectionGet { mode, .. }
            | Self::Coalesce { mode, .. } => !matches!(mode, PayloadEnumUseMode::Borrow),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum SharedReferenceExpression {
    New {
        payload: SharedPayload,
        value: Box<Rvalue>,
    },
    Local {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    NullableLocalAssumeNonNull {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    Property {
        payload: SharedPayload,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        payload: SharedPayload,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    Share {
        payload: SharedPayload,
        value: Box<SharedReferenceExpression>,
    },
    Coalesce {
        payload: SharedPayload,
        left: Box<NullableSharedReferenceExpression>,
        right: Box<SharedReferenceExpression>,
        transfer: bool,
    },
    CollectionIndex {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        remove: bool,
    },
}

impl SharedReferenceExpression {
    pub const fn payload(&self) -> SharedPayload {
        match self {
            Self::New { payload, .. }
            | Self::Local { payload, .. }
            | Self::NullableLocalAssumeNonNull { payload, .. }
            | Self::Property { payload, .. }
            | Self::Call { payload, .. }
            | Self::Share { payload, .. }
            | Self::Coalesce { payload, .. }
            | Self::CollectionIndex { payload, .. } => *payload,
        }
    }

    pub const fn owned_temporary(&self) -> Option<OwnedSharedTemporary> {
        match self {
            Self::New { .. } | Self::Share { .. } => Some(OwnedSharedTemporary::Strong),
            Self::Coalesce { transfer, .. } => {
                if *transfer {
                    Some(OwnedSharedTemporary::Strong)
                } else {
                    None
                }
            }
            Self::Local { transfer, .. } | Self::NullableLocalAssumeNonNull { transfer, .. } => {
                if *transfer {
                    Some(OwnedSharedTemporary::Strong)
                } else {
                    None
                }
            }
            Self::Call { return_borrow, .. } => {
                if !matches!(
                    return_borrow,
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    })
                ) {
                    Some(OwnedSharedTemporary::Strong)
                } else {
                    None
                }
            }
            Self::CollectionIndex { remove, .. } => {
                if *remove {
                    Some(OwnedSharedTemporary::Strong)
                } else {
                    None
                }
            }
            Self::Property { .. } => None,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum WeakReferenceExpression {
    Local {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    NullableLocalAssumeNonNull {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    Property {
        payload: SharedPayload,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        payload: SharedPayload,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    Create {
        payload: SharedPayload,
        value: Box<SharedReferenceExpression>,
    },
    Coalesce {
        payload: SharedPayload,
        left: Box<NullableWeakReferenceExpression>,
        right: Box<WeakReferenceExpression>,
        transfer: bool,
    },
    CollectionIndex {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        remove: bool,
    },
}

impl WeakReferenceExpression {
    pub const fn payload(&self) -> SharedPayload {
        match self {
            Self::Local { payload, .. }
            | Self::NullableLocalAssumeNonNull { payload, .. }
            | Self::Property { payload, .. }
            | Self::Call { payload, .. }
            | Self::Create { payload, .. }
            | Self::Coalesce { payload, .. }
            | Self::CollectionIndex { payload, .. } => *payload,
        }
    }

    pub const fn owned_temporary(&self) -> Option<OwnedSharedTemporary> {
        match self {
            Self::Create { .. } => Some(OwnedSharedTemporary::Weak),
            Self::Coalesce { transfer, .. } => {
                if *transfer {
                    Some(OwnedSharedTemporary::Weak)
                } else {
                    None
                }
            }
            Self::Local { transfer, .. } | Self::NullableLocalAssumeNonNull { transfer, .. } => {
                if *transfer {
                    Some(OwnedSharedTemporary::Weak)
                } else {
                    None
                }
            }
            Self::Call { return_borrow, .. } => {
                if !matches!(
                    return_borrow,
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    })
                ) {
                    Some(OwnedSharedTemporary::Weak)
                } else {
                    None
                }
            }
            Self::CollectionIndex { remove, .. } => {
                if *remove {
                    Some(OwnedSharedTemporary::Weak)
                } else {
                    None
                }
            }
            Self::Property { .. } => None,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableSharedReferenceExpression {
    Null(SharedPayload),
    Shared(SharedReferenceExpression),
    Local {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    Property {
        payload: SharedPayload,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        payload: SharedPayload,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    Acquire {
        payload: SharedPayload,
        value: Box<WeakReferenceExpression>,
    },
    NullSafeShare {
        payload: SharedPayload,
        value: Box<NullableSharedReferenceExpression>,
    },
    NullSafeAcquire {
        payload: SharedPayload,
        value: Box<NullableWeakReferenceExpression>,
    },
    Coalesce {
        payload: SharedPayload,
        left: Box<NullableSharedReferenceExpression>,
        right: Box<NullableSharedReferenceExpression>,
        transfer: bool,
    },
    DictionaryGet {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
        stored_nullable: bool,
    },
    CollectionIndex {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        remove: bool,
    },
}

impl NullableSharedReferenceExpression {
    pub const fn payload(&self) -> SharedPayload {
        match self {
            Self::Null(payload)
            | Self::Local { payload, .. }
            | Self::Property { payload, .. }
            | Self::Call { payload, .. }
            | Self::Acquire { payload, .. }
            | Self::NullSafeShare { payload, .. }
            | Self::NullSafeAcquire { payload, .. }
            | Self::Coalesce { payload, .. }
            | Self::DictionaryGet { payload, .. }
            | Self::CollectionIndex { payload, .. } => *payload,
            Self::Shared(value) => value.payload(),
        }
    }

    pub const fn owned_temporary(&self) -> Option<OwnedSharedTemporary> {
        match self {
            Self::Shared(value) => value.owned_temporary(),
            Self::Local { transfer, .. } => {
                if *transfer {
                    Some(OwnedSharedTemporary::Strong)
                } else {
                    None
                }
            }
            Self::Call { return_borrow, .. } => {
                if !matches!(
                    return_borrow,
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    })
                ) {
                    Some(OwnedSharedTemporary::Strong)
                } else {
                    None
                }
            }
            Self::Acquire { .. } => Some(OwnedSharedTemporary::Strong),
            Self::NullSafeShare { .. } | Self::NullSafeAcquire { .. } => {
                Some(OwnedSharedTemporary::Strong)
            }
            Self::Coalesce { transfer, .. } => {
                if *transfer {
                    Some(OwnedSharedTemporary::Strong)
                } else {
                    None
                }
            }
            Self::DictionaryGet { access, .. } => {
                if access.removes_element() {
                    Some(OwnedSharedTemporary::Strong)
                } else {
                    None
                }
            }
            Self::CollectionIndex { remove, .. } => {
                if *remove {
                    Some(OwnedSharedTemporary::Strong)
                } else {
                    None
                }
            }
            Self::Null(_) | Self::Property { .. } => None,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableWeakReferenceExpression {
    Null(SharedPayload),
    Weak(WeakReferenceExpression),
    Local {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    Property {
        payload: SharedPayload,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        payload: SharedPayload,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    NullSafeCreate {
        payload: SharedPayload,
        value: Box<NullableSharedReferenceExpression>,
    },
    Coalesce {
        payload: SharedPayload,
        left: Box<NullableWeakReferenceExpression>,
        right: Box<NullableWeakReferenceExpression>,
        transfer: bool,
    },
    DictionaryGet {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
        stored_nullable: bool,
    },
    CollectionIndex {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        remove: bool,
    },
}

impl NullableWeakReferenceExpression {
    pub const fn payload(&self) -> SharedPayload {
        match self {
            Self::Null(payload)
            | Self::Local { payload, .. }
            | Self::Property { payload, .. }
            | Self::Call { payload, .. }
            | Self::NullSafeCreate { payload, .. }
            | Self::Coalesce { payload, .. }
            | Self::DictionaryGet { payload, .. }
            | Self::CollectionIndex { payload, .. } => *payload,
            Self::Weak(value) => value.payload(),
        }
    }

    pub const fn owned_temporary(&self) -> Option<OwnedSharedTemporary> {
        match self {
            Self::Weak(value) => value.owned_temporary(),
            Self::Local { transfer, .. } => {
                if *transfer {
                    Some(OwnedSharedTemporary::Weak)
                } else {
                    None
                }
            }
            Self::Call { return_borrow, .. } => {
                if !matches!(
                    return_borrow,
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    })
                ) {
                    Some(OwnedSharedTemporary::Weak)
                } else {
                    None
                }
            }
            Self::NullSafeCreate { .. } => Some(OwnedSharedTemporary::Weak),
            Self::Coalesce { transfer, .. } => {
                if *transfer {
                    Some(OwnedSharedTemporary::Weak)
                } else {
                    None
                }
            }
            Self::DictionaryGet { access, .. } => {
                if access.removes_element() {
                    Some(OwnedSharedTemporary::Weak)
                } else {
                    None
                }
            }
            Self::CollectionIndex { remove, .. } => {
                if *remove {
                    Some(OwnedSharedTemporary::Weak)
                } else {
                    None
                }
            }
            Self::Null(_) | Self::Property { .. } => None,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum WritableSharedReferenceExpression {
    New {
        payload: SharedPayload,
        value: Box<Rvalue>,
    },
    Local {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    NullableLocalAssumeNonNull {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    Property {
        payload: SharedPayload,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        payload: SharedPayload,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    Share {
        payload: SharedPayload,
        value: Box<WritableSharedReferenceExpression>,
    },
    Coalesce {
        payload: SharedPayload,
        left: Box<NullableWritableSharedReferenceExpression>,
        right: Box<WritableSharedReferenceExpression>,
        transfer: bool,
    },
    CollectionIndex {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        remove: bool,
    },
}

impl WritableSharedReferenceExpression {
    pub const fn payload(&self) -> SharedPayload {
        match self {
            Self::New { payload, .. }
            | Self::Local { payload, .. }
            | Self::NullableLocalAssumeNonNull { payload, .. }
            | Self::Property { payload, .. }
            | Self::Call { payload, .. }
            | Self::Share { payload, .. }
            | Self::Coalesce { payload, .. }
            | Self::CollectionIndex { payload, .. } => *payload,
        }
    }

    pub const fn owned_temporary(&self) -> bool {
        match self {
            Self::New { .. } | Self::Share { .. } => true,
            Self::Local { transfer, .. }
            | Self::NullableLocalAssumeNonNull { transfer, .. }
            | Self::Coalesce { transfer, .. } => *transfer,
            Self::Call { return_borrow, .. } => !matches!(
                return_borrow,
                Some(ReturnBorrow {
                    kind: ReturnBorrowKind::Value,
                    ..
                })
            ),
            Self::CollectionIndex { remove, .. } => *remove,
            Self::Property { .. } => false,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum WritableWeakReferenceExpression {
    Local {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    NullableLocalAssumeNonNull {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    Property {
        payload: SharedPayload,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        payload: SharedPayload,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    Create {
        payload: SharedPayload,
        value: Box<WritableSharedReferenceExpression>,
    },
    Coalesce {
        payload: SharedPayload,
        left: Box<NullableWritableWeakReferenceExpression>,
        right: Box<WritableWeakReferenceExpression>,
        transfer: bool,
    },
    CollectionIndex {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        remove: bool,
    },
}

impl WritableWeakReferenceExpression {
    pub const fn payload(&self) -> SharedPayload {
        match self {
            Self::Local { payload, .. }
            | Self::NullableLocalAssumeNonNull { payload, .. }
            | Self::Property { payload, .. }
            | Self::Call { payload, .. }
            | Self::Create { payload, .. }
            | Self::Coalesce { payload, .. }
            | Self::CollectionIndex { payload, .. } => *payload,
        }
    }

    pub const fn owned_temporary(&self) -> bool {
        match self {
            Self::Create { .. } => true,
            Self::Local { transfer, .. }
            | Self::NullableLocalAssumeNonNull { transfer, .. }
            | Self::Coalesce { transfer, .. } => *transfer,
            Self::Call { return_borrow, .. } => !matches!(
                return_borrow,
                Some(ReturnBorrow {
                    kind: ReturnBorrowKind::Value,
                    ..
                })
            ),
            Self::CollectionIndex { remove, .. } => *remove,
            Self::Property { .. } => false,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableWritableSharedReferenceExpression {
    Null(SharedPayload),
    Strong(WritableSharedReferenceExpression),
    Local {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    Property {
        payload: SharedPayload,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        payload: SharedPayload,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    Acquire {
        payload: SharedPayload,
        value: Box<WritableWeakReferenceExpression>,
    },
    NullSafeShare {
        payload: SharedPayload,
        value: Box<NullableWritableSharedReferenceExpression>,
    },
    NullSafeAcquire {
        payload: SharedPayload,
        value: Box<NullableWritableWeakReferenceExpression>,
    },
    Coalesce {
        payload: SharedPayload,
        left: Box<NullableWritableSharedReferenceExpression>,
        right: Box<NullableWritableSharedReferenceExpression>,
        transfer: bool,
    },
    DictionaryGet {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
        stored_nullable: bool,
    },
}

impl NullableWritableSharedReferenceExpression {
    pub const fn payload(&self) -> SharedPayload {
        match self {
            Self::Null(payload)
            | Self::Local { payload, .. }
            | Self::Property { payload, .. }
            | Self::Call { payload, .. }
            | Self::Acquire { payload, .. }
            | Self::NullSafeShare { payload, .. }
            | Self::NullSafeAcquire { payload, .. }
            | Self::Coalesce { payload, .. }
            | Self::DictionaryGet { payload, .. } => *payload,
            Self::Strong(value) => value.payload(),
        }
    }

    pub const fn owned_temporary(&self) -> bool {
        match self {
            Self::Strong(value) => value.owned_temporary(),
            Self::Local { transfer, .. } | Self::Coalesce { transfer, .. } => *transfer,
            Self::Call { return_borrow, .. } => !matches!(
                return_borrow,
                Some(ReturnBorrow {
                    kind: ReturnBorrowKind::Value,
                    ..
                })
            ),
            Self::Acquire { .. } | Self::NullSafeShare { .. } | Self::NullSafeAcquire { .. } => {
                true
            }
            Self::DictionaryGet { access, .. } => access.removes_element(),
            Self::Null(_) | Self::Property { .. } => false,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableWritableWeakReferenceExpression {
    Null(SharedPayload),
    Weak(WritableWeakReferenceExpression),
    Local {
        payload: SharedPayload,
        local: LocalId,
        transfer: bool,
    },
    Property {
        payload: SharedPayload,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        payload: SharedPayload,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    NullSafeCreate {
        payload: SharedPayload,
        value: Box<NullableWritableSharedReferenceExpression>,
    },
    Coalesce {
        payload: SharedPayload,
        left: Box<NullableWritableWeakReferenceExpression>,
        right: Box<NullableWritableWeakReferenceExpression>,
        transfer: bool,
    },
    DictionaryGet {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
        stored_nullable: bool,
    },
}

impl NullableWritableWeakReferenceExpression {
    pub const fn payload(&self) -> SharedPayload {
        match self {
            Self::Null(payload)
            | Self::Local { payload, .. }
            | Self::Property { payload, .. }
            | Self::Call { payload, .. }
            | Self::NullSafeCreate { payload, .. }
            | Self::Coalesce { payload, .. }
            | Self::DictionaryGet { payload, .. } => *payload,
            Self::Weak(value) => value.payload(),
        }
    }

    pub const fn owned_temporary(&self) -> bool {
        match self {
            Self::Weak(value) => value.owned_temporary(),
            Self::Local { transfer, .. } | Self::Coalesce { transfer, .. } => *transfer,
            Self::Call { return_borrow, .. } => !matches!(
                return_borrow,
                Some(ReturnBorrow {
                    kind: ReturnBorrowKind::Value,
                    ..
                })
            ),
            Self::NullSafeCreate { .. } => true,
            Self::DictionaryGet { access, .. } => access.removes_element(),
            Self::Null(_) | Self::Property { .. } => false,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum SharedReferenceAccessExpression {
    Local {
        payload: SharedPayload,
        local: LocalId,
        writable: bool,
        transfer: bool,
    },
    NullableLocalAssumeNonNull {
        payload: SharedPayload,
        local: LocalId,
        writable: bool,
        transfer: bool,
    },
    Property {
        payload: SharedPayload,
        object: LocalId,
        property: PropertyId,
        writable: bool,
    },
    CollectionIndex {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        writable: bool,
        remove: bool,
    },
    Call {
        payload: SharedPayload,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
        writable: bool,
    },
    Acquire {
        payload: SharedPayload,
        value: Box<WritableSharedReferenceExpression>,
        writable: bool,
        span: Span,
    },
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableSharedReferenceAccessExpression {
    Null {
        payload: SharedPayload,
        writable: bool,
    },
    Access(Box<SharedReferenceAccessExpression>),
    Local {
        payload: SharedPayload,
        local: LocalId,
        writable: bool,
        transfer: bool,
    },
    Property {
        payload: SharedPayload,
        object: LocalId,
        property: PropertyId,
        writable: bool,
    },
    CollectionIndex {
        index_span: Span,
        payload: SharedPayload,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        writable: bool,
        remove: bool,
    },
    CollectionGet {
        index_span: Span,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
        stored: SharedAccessType,
    },
    Call {
        payload: SharedPayload,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
        writable: bool,
    },
    NullSafeAcquire {
        payload: SharedPayload,
        value: Box<NullableWritableSharedReferenceExpression>,
        writable: bool,
        span: Span,
    },
}

impl NullableSharedReferenceAccessExpression {
    pub const fn payload(&self) -> SharedPayload {
        match self {
            Self::Null { payload, .. }
            | Self::Local { payload, .. }
            | Self::Property { payload, .. }
            | Self::CollectionIndex { payload, .. }
            | Self::Call { payload, .. }
            | Self::NullSafeAcquire { payload, .. } => *payload,
            Self::CollectionGet { stored, .. } => stored.payload,
            Self::Access(value) => value.payload(),
        }
    }

    pub const fn writable(&self) -> bool {
        match self {
            Self::Null { writable, .. }
            | Self::Local { writable, .. }
            | Self::Property { writable, .. }
            | Self::CollectionIndex { writable, .. }
            | Self::Call { writable, .. }
            | Self::NullSafeAcquire { writable, .. } => *writable,
            Self::CollectionGet { stored, .. } => stored.writable,
            Self::Access(value) => value.writable(),
        }
    }

    pub const fn ty(&self) -> Type {
        if self.writable() {
            Type::NullableWritableSharedReferenceAccess(self.payload())
        } else {
            Type::NullableReadonlySharedReferenceAccess(self.payload())
        }
    }

    pub const fn owned_temporary(&self) -> bool {
        match self {
            Self::Access(value) => value.owned_temporary(),
            Self::Local { transfer, .. } => *transfer,
            Self::Call { return_borrow, .. } => !matches!(
                return_borrow,
                Some(ReturnBorrow {
                    kind: ReturnBorrowKind::Value,
                    ..
                })
            ),
            Self::NullSafeAcquire { .. } => true,
            Self::CollectionIndex { remove, .. } => *remove,
            Self::CollectionGet { access, .. } => access.removes_element(),
            Self::Null { .. } | Self::Property { .. } => false,
        }
    }
}

impl SharedReferenceAccessExpression {
    pub const fn payload(&self) -> SharedPayload {
        match self {
            Self::Local { payload, .. }
            | Self::NullableLocalAssumeNonNull { payload, .. }
            | Self::Property { payload, .. }
            | Self::CollectionIndex { payload, .. }
            | Self::Call { payload, .. }
            | Self::Acquire { payload, .. } => *payload,
        }
    }

    pub const fn writable(&self) -> bool {
        match self {
            Self::Local { writable, .. }
            | Self::NullableLocalAssumeNonNull { writable, .. }
            | Self::Property { writable, .. }
            | Self::CollectionIndex { writable, .. }
            | Self::Call { writable, .. }
            | Self::Acquire { writable, .. } => *writable,
        }
    }

    pub const fn ty(&self) -> Type {
        if self.writable() {
            Type::WritableSharedReferenceAccess(self.payload())
        } else {
            Type::ReadonlySharedReferenceAccess(self.payload())
        }
    }

    pub const fn owned_temporary(&self) -> bool {
        match self {
            Self::Acquire { .. } => true,
            Self::Local { transfer, .. } | Self::NullableLocalAssumeNonNull { transfer, .. } => {
                *transfer
            }
            Self::Call { return_borrow, .. } => !matches!(
                return_borrow,
                Some(ReturnBorrow {
                    kind: ReturnBorrowKind::Value,
                    ..
                })
            ),
            Self::CollectionIndex { remove, .. } => *remove,
            Self::Property { .. } => false,
        }
    }
}

/// A region owns only its inline descriptor, never its source byte storage.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum RegionExpression {
    CollectionIndex {
        kind: RegionType,
        collection: LocalId,
        index: Box<Rvalue>,
        index_span: Span,
        positional: bool,
        remove: bool,
    },
    Region {
        kind: RegionType,
        source: Box<Rvalue>,
        offset: Box<Rvalue>,
        length: Box<Rvalue>,
        span: Span,
    },
    Local {
        kind: RegionType,
        local: LocalId,
        transfer: bool,
    },
    Call {
        kind: RegionType,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    AssumePresent {
        kind: RegionType,
        value: Box<NullableRegionExpression>,
    },
    Coalesce {
        kind: RegionType,
        left: Box<NullableRegionExpression>,
        right: Box<RegionExpression>,
    },
    /// A region over foreign memory (Decision 0148 section 10): `length`
    /// elements at `data`, a pointer local a
    /// [`PointerOperation::ForeignRange`] checked. The region borrows
    /// `owner`, the place whose destructor releases the memory, as a
    /// region borrows its source; reading `owner` has no effect.
    Foreign {
        kind: RegionType,
        owner: Box<Rvalue>,
        data: LocalId,
        length: LocalId,
    },
}

impl RegionExpression {
    pub const fn kind(&self) -> RegionType {
        match self {
            Self::Region { kind, .. }
            | Self::Local { kind, .. }
            | Self::Call { kind, .. }
            | Self::AssumePresent { kind, .. }
            | Self::CollectionIndex { kind, .. }
            | Self::Coalesce { kind, .. }
            | Self::Foreign { kind, .. } => *kind,
        }
    }

    pub fn borrows_descriptor(&self) -> bool {
        self.kind().is_writable()
            && match self {
                Self::Local { transfer, .. } => !transfer,
                Self::CollectionIndex { remove, .. } => !remove,
                Self::AssumePresent { value, .. } => value.borrows_descriptor(),
                Self::Coalesce { left, right, .. } => {
                    left.borrows_descriptor() || right.borrows_descriptor()
                }
                Self::Region { .. } | Self::Call { .. } | Self::Foreign { .. } => false,
            }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableRegionExpression {
    CollectionIndex {
        kind: RegionType,
        collection: LocalId,
        index: Box<Rvalue>,
        index_span: Span,
        positional: bool,
        remove: bool,
    },
    CollectionGet {
        kind: RegionType,
        collection: LocalId,
        key: Box<Rvalue>,
        index_span: Span,
        access: NullableCollectionAccess,
    },
    Null {
        kind: RegionType,
    },
    Present(RegionExpression),
    Local {
        kind: RegionType,
        local: LocalId,
        transfer: bool,
    },
    Call {
        kind: RegionType,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
}

impl NullableRegionExpression {
    pub const fn kind(&self) -> RegionType {
        match self {
            Self::Null { kind }
            | Self::Local { kind, .. }
            | Self::Call { kind, .. }
            | Self::CollectionIndex { kind, .. }
            | Self::CollectionGet { kind, .. } => *kind,
            Self::Present(value) => value.kind(),
        }
    }

    pub fn borrows_descriptor(&self) -> bool {
        match self {
            Self::Null { .. } | Self::Call { .. } => false,
            Self::Present(value) => value.borrows_descriptor(),
            Self::Local { kind, transfer, .. } => kind.is_writable() && !transfer,
            Self::CollectionIndex { kind, remove, .. } => kind.is_writable() && !remove,
            Self::CollectionGet { kind, access, .. } => {
                kind.is_writable() && !access.removes_element()
            }
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum CollectionExpression {
    InterfaceReceiver {
        collection: CollectionTypeId,
        receiver: LocalId,
        vtable: InterfaceVtableId,
    },
    IteratorSource {
        collection: CollectionTypeId,
        receiver: LocalId,
        vtable: InterfaceVtableId,
    },
    Local {
        collection: CollectionTypeId,
        local: LocalId,
        transfer: bool,
        assume_non_null: bool,
    },
    Literal {
        collection: CollectionTypeId,
        entries: Vec<CollectionEntry>,
    },
    Fill {
        collection: CollectionTypeId,
        value: Box<Rvalue>,
        count: Box<IntegerExpression>,
        count_span: Span,
    },
    /// Allocates capacity without creating live elements. Generated duplication
    /// loops publish each element only after its owned value is complete.
    ConstructionCapacity {
        collection: CollectionTypeId,
        count: Box<IntegerExpression>,
        count_span: Span,
    },
    FinishConstruction {
        collection: CollectionTypeId,
        source: LocalId,
    },
    Index {
        collection: CollectionTypeId,
        source: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        index_span: Span,
        transfer: bool,
    },
    Property {
        collection: CollectionTypeId,
        object: LocalId,
        property: PropertyId,
        assume_non_null: bool,
    },
    SharedAccessPayload {
        collection: CollectionTypeId,
        access: LocalId,
        writable: bool,
    },
    From {
        collection: CollectionTypeId,
        source: LocalId,
        transfer: bool,
        algebra: Option<(SetAlgebraOp, LocalId)>,
    },
    FromBytes {
        collection: CollectionTypeId,
        source: LocalId,
    },
    BytesFromArray {
        collection: CollectionTypeId,
        source: LocalId,
    },
    BytesAllocate {
        collection: CollectionTypeId,
        length: Box<IntegerExpression>,
        length_span: Span,
    },
    ReadFileBytes {
        collection: CollectionTypeId,
        path: Box<StringExpression>,
        path_span: Span,
    },
    ReadStdinBytes {
        collection: CollectionTypeId,
    },
    /// `CString::from($text)` and `Utf16String::from($text)` (Decision
    /// 0148 section 9): a new NUL-terminated buffer of the text's code
    /// units. Text that contains NUL panics with P1705 at `span`.
    ForeignString {
        collection: CollectionTypeId,
        text: Box<StringExpression>,
        span: Span,
    },
    StringIntrinsic(Box<StringIntrinsicCall>),
    Call {
        collection: CollectionTypeId,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableCollectionExpression {
    Null(CollectionTypeId),
    /// `CString::tryFrom($text)` and `Utf16String::tryFrom($text)`: as
    /// [`CollectionExpression::ForeignString`], absent for text that
    /// contains NUL.
    TryForeignString {
        collection: CollectionTypeId,
        text: Box<StringExpression>,
    },
    Collection(CollectionExpression),
    Local {
        collection: CollectionTypeId,
        local: LocalId,
        transfer: bool,
    },
    Index {
        collection: CollectionTypeId,
        source: LocalId,
        index: Box<Rvalue>,
        positional: bool,
        index_span: Span,
        transfer: bool,
    },
    CollectionGet {
        collection: CollectionTypeId,
        source: LocalId,
        key: Box<Rvalue>,
        index_span: Span,
        access: NullableCollectionAccess,
    },
    Property {
        collection: CollectionTypeId,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        collection: CollectionTypeId,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    Coalesce {
        collection: CollectionTypeId,
        left: Box<NullableCollectionExpression>,
        right: Box<NullableCollectionExpression>,
        transfer: bool,
    },
}

impl NullableCollectionExpression {
    pub const fn collection(&self) -> CollectionTypeId {
        match self {
            Self::Null(collection)
            | Self::TryForeignString { collection, .. }
            | Self::Local { collection, .. }
            | Self::Index { collection, .. }
            | Self::CollectionGet { collection, .. }
            | Self::Property { collection, .. }
            | Self::Call { collection, .. }
            | Self::Coalesce { collection, .. } => *collection,
            Self::Collection(value) => value.collection(),
        }
    }

    pub const fn owned_temporary_collection(&self) -> Option<CollectionTypeId> {
        match self {
            Self::Collection(value) => value.owned_temporary_collection(),
            Self::Local {
                collection,
                transfer: true,
                ..
            }
            | Self::Index {
                collection,
                transfer: true,
                ..
            }
            | Self::Call {
                collection,
                return_borrow:
                    None
                    | Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Retained,
                        ..
                    }),
                ..
            }
            | Self::Coalesce {
                collection,
                transfer: true,
                ..
            }
            | Self::TryForeignString { collection, .. } => Some(*collection),
            Self::CollectionGet {
                collection, access, ..
            } if access.removes_element() => Some(*collection),
            Self::Null(_)
            | Self::Local { .. }
            | Self::Index { .. }
            | Self::CollectionGet { .. }
            | Self::Property { .. }
            | Self::Call { .. }
            | Self::Coalesce { .. } => None,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum SetAlgebraOp {
    Union,
    Intersect,
    Difference,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum NullableCollectionAccess {
    Get,
    Index,
    Remove,
    RemoveAt,
    First,
    Last,
    Pop,
    PopFront,
    PopBack,
    At,
}

impl NullableCollectionAccess {
    pub const fn removes_element(self) -> bool {
        matches!(
            self,
            Self::Remove | Self::RemoveAt | Self::Pop | Self::PopFront | Self::PopBack
        )
    }
}

impl CollectionExpression {
    pub const fn collection(&self) -> CollectionTypeId {
        match self {
            Self::InterfaceReceiver { collection, .. }
            | Self::IteratorSource { collection, .. }
            | Self::Local { collection, .. }
            | Self::Literal { collection, .. }
            | Self::Fill { collection, .. }
            | Self::ConstructionCapacity { collection, .. }
            | Self::Index { collection, .. }
            | Self::Property { collection, .. }
            | Self::SharedAccessPayload { collection, .. }
            | Self::From { collection, .. }
            | Self::FinishConstruction { collection, .. }
            | Self::FromBytes { collection, .. }
            | Self::BytesFromArray { collection, .. }
            | Self::BytesAllocate { collection, .. }
            | Self::ReadFileBytes { collection, .. }
            | Self::ReadStdinBytes { collection }
            | Self::ForeignString { collection, .. }
            | Self::Call { collection, .. } => *collection,
            Self::StringIntrinsic(call) => match call.result {
                Type::Collection(collection) => collection,
                _ => panic!("validated String intrinsic collection result"),
            },
        }
    }

    pub const fn owned_temporary_collection(&self) -> Option<CollectionTypeId> {
        match self {
            Self::Local {
                collection,
                transfer: true,
                ..
            }
            | Self::Literal { collection, .. }
            | Self::Fill { collection, .. }
            | Self::ConstructionCapacity { collection, .. }
            | Self::Index {
                collection,
                transfer: true,
                ..
            }
            | Self::From { collection, .. }
            | Self::FinishConstruction { collection, .. }
            | Self::FromBytes { collection, .. }
            | Self::BytesFromArray { collection, .. }
            | Self::BytesAllocate { collection, .. }
            | Self::ReadFileBytes { collection, .. }
            | Self::ReadStdinBytes { collection }
            | Self::ForeignString { collection, .. }
            | Self::Call {
                collection,
                return_borrow:
                    None
                    | Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Retained,
                        ..
                    }),
                ..
            } => Some(*collection),
            Self::StringIntrinsic(call) => match call.result {
                Type::Collection(collection) => Some(collection),
                _ => None,
            },
            Self::InterfaceReceiver { .. }
            | Self::IteratorSource { .. }
            | Self::Local {
                transfer: false, ..
            }
            | Self::Index {
                transfer: false, ..
            }
            | Self::Property { .. }
            | Self::SharedAccessPayload { .. }
            | Self::Call {
                return_borrow:
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    }),
                ..
            } => None,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct CollectionEntry {
    pub key: Option<Rvalue>,
    pub value: Rvalue,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MixedTag {
    Bool,
    Integer(IntegerType),
    Float(FloatType),
    String,
    Class(ClassId),
    Interface(InterfaceTypeId),
    Enum(EnumId),
    PayloadEnum(PayloadEnumType),
    Function(FunctionTypeId),
    Inline(crate::inline_value::InlineValueType),
    /// A data or C function pointer of the exact checked pointer type. Its
    /// payload is the one-word inline pointer value.
    Pointer(PointerTypeId),
    /// A foreign struct or union (Decision 0148 section 6), boxed as a copy
    /// of its C layout.
    ForeignAggregate(ForeignAggregateType),
    /// A C boundary value (Decision 0148 section 5): the target integer of
    /// its width, distinct from that integer.
    Boundary(crate::foreign::CBoundaryType),
}

impl MixedTag {
    pub const ERROR: Self = Self::Interface(InterfaceTypeId::ERROR);

    pub const fn ty(self) -> Type {
        match self {
            Self::Bool => Type::Scalar(ScalarType::Bool),
            Self::Integer(ty) => Type::Scalar(ScalarType::Integer(ty)),
            Self::Float(ty) => Type::Scalar(ScalarType::Float(ty)),
            Self::String => Type::String,
            Self::Class(class) => Type::Class(class),
            Self::Interface(interface) => Type::Interface(interface),
            Self::Enum(enum_id) => Type::Scalar(ScalarType::Enum(enum_id)),
            Self::PayloadEnum(ty) => Type::PayloadEnum(ty),
            Self::Function(ty) => Type::Function(ty),
            Self::Inline(ty) => Type::Scalar(ScalarType::Inline(ty)),
            Self::Pointer(_) => Type::Scalar(ScalarType::Inline(
                crate::inline_value::InlineValueType::Pointer,
            )),
            Self::ForeignAggregate(ty) => Type::ForeignAggregate(ty),
            Self::Boundary(boundary) => Type::Scalar(ScalarType::Integer(
                crate::c_layout::CTarget::host().boundary_integer(boundary),
            )),
        }
    }

    pub const fn has_structural_type_id(self) -> bool {
        matches!(
            self,
            Self::Class(_)
                | Self::Interface(_)
                | Self::Enum(_)
                | Self::PayloadEnum(_)
                | Self::Function(_)
                | Self::Inline(_)
                | Self::Pointer(_)
                | Self::ForeignAggregate(_)
                | Self::Boundary(_)
        )
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum MixedOwnership {
    None,
    ShellOnly,
    Owned,
}

impl MixedOwnership {
    pub const fn has_shell(self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum MixedExpression {
    Null,
    Local {
        local: LocalId,
        transfer: bool,
    },
    Property {
        object: LocalId,
        property: PropertyId,
    },
    Call {
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    /// A scalar boxed with its exact tag. The tag is the scalar's type,
    /// except that a pointer's names its checked pointer type.
    BoxValue {
        value: ValueExpression,
        tag: MixedTag,
    },
    /// A copy of a foreign struct or union, tagged with its type.
    BoxForeignAggregate(ForeignAggregateExpression),
    BoxString {
        value: StringExpression,
        payload_owned: bool,
    },
    BoxClass {
        value: ClassExpression,
        payload_owned: bool,
    },
    BoxInterface {
        value: Box<InterfaceExpression>,
        payload_owned: bool,
    },
    BoxPayloadEnum {
        value: Box<PayloadEnumExpression>,
    },
    BoxFunction {
        value: Box<FunctionExpression>,
        payload_owned: bool,
    },
    CollectionIndex {
        index_span: Span,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        transfer: bool,
        remove: bool,
    },
}

impl MixedExpression {
    pub const fn ownership(&self) -> MixedOwnership {
        match self {
            Self::Null => MixedOwnership::None,
            Self::Local { transfer: true, .. } | Self::CollectionIndex { transfer: true, .. } => {
                MixedOwnership::Owned
            }
            Self::Call {
                return_borrow:
                    None
                    | Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Retained,
                        ..
                    }),
                ..
            } => MixedOwnership::Owned,
            Self::BoxValue { .. } | Self::BoxForeignAggregate(_) => MixedOwnership::ShellOnly,
            Self::BoxPayloadEnum { .. } => MixedOwnership::Owned,
            Self::BoxString { payload_owned, .. }
            | Self::BoxClass { payload_owned, .. }
            | Self::BoxInterface { payload_owned, .. }
            | Self::BoxFunction { payload_owned, .. } => {
                if *payload_owned {
                    MixedOwnership::Owned
                } else {
                    MixedOwnership::ShellOnly
                }
            }
            Self::Local {
                transfer: false, ..
            }
            | Self::Property { .. }
            | Self::Call {
                return_borrow:
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    }),
                ..
            }
            | Self::CollectionIndex {
                transfer: false, ..
            } => MixedOwnership::None,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableMixedExpression {
    Null,
    Mixed(MixedExpression),
    BoxNullablePayloadEnum(Box<NullablePayloadEnumExpression>),
    Local {
        local: LocalId,
        transfer: bool,
    },
    CollectionIndex {
        index_span: Span,
        collection: LocalId,
        index: Box<Rvalue>,
        positional: bool,
        transfer: bool,
        remove: bool,
    },
    CollectionGet {
        collection: LocalId,
        key: Box<Rvalue>,
        index_span: Span,
        access: NullableCollectionAccess,
    },
    Property {
        object: LocalId,
        property: PropertyId,
    },
    Call {
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    Coalesce {
        left: Box<NullableMixedExpression>,
        right: Box<NullableMixedExpression>,
        transfer: bool,
    },
}

impl NullableMixedExpression {
    pub const fn ownership(&self) -> MixedOwnership {
        match self {
            Self::CollectionGet { access, .. } => {
                if access.removes_element() {
                    MixedOwnership::Owned
                } else {
                    MixedOwnership::None
                }
            }
            Self::Mixed(value) => value.ownership(),
            Self::BoxNullablePayloadEnum(_) => MixedOwnership::Owned,
            Self::Local { transfer: true, .. }
            | Self::CollectionIndex { transfer: true, .. }
            | Self::Coalesce { .. } => MixedOwnership::Owned,
            Self::Call {
                return_borrow:
                    None
                    | Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Retained,
                        ..
                    }),
                ..
            } => MixedOwnership::Owned,
            Self::Null
            | Self::Local {
                transfer: false, ..
            }
            | Self::CollectionIndex {
                transfer: false, ..
            }
            | Self::Property { .. }
            | Self::Call {
                return_borrow:
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    }),
                ..
            } => MixedOwnership::None,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableScalarExpression {
    Null(ScalarType),
    InlineClaim {
        ty: crate::inline_value::InlineValueType,
        value: Box<NullableScalarExpression>,
        mode: InlineValueUseMode,
    },
    TransferGroupKey {
        group: LocalId,
        key: crate::inline_value::InlineValueType,
    },
    Value(ValueExpression),
    Local {
        ty: ScalarType,
        local: LocalId,
    },
    Property {
        ty: ScalarType,
        object: LocalId,
        property: PropertyId,
    },
    Static {
        ty: ScalarType,
        id: StaticId,
    },
    Call {
        ty: ScalarType,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    NullSafeProperty {
        ty: ScalarType,
        object: Box<NullableClassExpression>,
        property: PropertyId,
    },
    NullSafeCall {
        ty: ScalarType,
        object: Box<NullableClassExpression>,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    EnumBacking {
        enum_id: EnumId,
        value: Box<NullableScalarExpression>,
    },
    Coalesce {
        ty: ScalarType,
        left: Box<NullableScalarExpression>,
        right: Box<NullableScalarExpression>,
    },
    DictionaryGet {
        index_span: Span,
        ty: ScalarType,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
    },
    CollectionIndexOf {
        collection: LocalId,
        value: Box<Rvalue>,
    },
    /// `Int::parse(string)` / `Float::parse(string)`: parses the string and yields
    /// `?ty`, producing the absent value when the text is not a valid number.
    Parse {
        ty: ScalarType,
        value: Box<StringExpression>,
    },
    /// `CLong::tryFrom($value)` and the other boundary types' `tryFrom`
    /// (Decision 0148 section 5): `value` converted to `ty`, the integer of
    /// `boundary` on this target, or the absent value when it does not fit.
    TryConvert {
        ty: IntegerType,
        boundary: crate::foreign::CBoundaryType,
        value: Box<IntegerExpression>,
    },
    StringIntrinsic(Box<StringIntrinsicCall>),
}

impl NullableScalarExpression {
    pub const fn ty(&self) -> ScalarType {
        match self {
            Self::Null(ty)
            | Self::Local { ty, .. }
            | Self::Property { ty, .. }
            | Self::Static { ty, .. }
            | Self::Call { ty, .. }
            | Self::NullSafeProperty { ty, .. }
            | Self::NullSafeCall { ty, .. }
            | Self::Coalesce { ty, .. }
            | Self::DictionaryGet { ty, .. }
            | Self::Parse { ty, .. } => *ty,
            Self::EnumBacking { .. } => ScalarType::Integer(IntegerType::Int64),
            Self::CollectionIndexOf { .. } => ScalarType::Integer(IntegerType::Int64),
            Self::TryConvert { ty, .. } => ScalarType::Integer(*ty),
            Self::TransferGroupKey { key, .. } => ScalarType::Inline(*key),
            Self::InlineClaim { ty, .. } => ScalarType::Inline(*ty),
            Self::StringIntrinsic(call) => match call.result {
                Type::NullableScalar(ty) => ty,
                _ => panic!("validated String intrinsic nullable scalar result"),
            },
            Self::Value(value) => value.ty(),
        }
    }

    pub const fn owned_inline_temporary(&self) -> bool {
        match self {
            Self::InlineClaim { mode, .. } => mode.owns_claim(),
            Self::DictionaryGet {
                ty: ScalarType::Inline(ty),
                access,
                ..
            } => ty.requires_owned_cleanup() && access.removes_element(),
            Self::Value(ValueExpression::Inline(value)) => value.owned_temporary(),
            Self::Call {
                ty: ScalarType::Inline(ty),
                ..
            }
            | Self::NullSafeCall {
                ty: ScalarType::Inline(ty),
                ..
            } => ty.requires_owned_cleanup(),
            Self::Coalesce { left, right, .. } => {
                (left.owned_inline_temporary() || matches!(**left, Self::Null(_)))
                    && (right.owned_inline_temporary() || matches!(**right, Self::Null(_)))
            }
            _ => false,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum ClassExpression {
    /// Retain the checked receiver domain while converting to a base ABI.
    Upcast {
        class: ClassId,
        value: Box<ClassExpression>,
    },
    /// Opaque, non-owning readiness view of a live compiler-owned file.
    FileReadinessSource { class: ClassId, file: LocalId },
    /// Process-owned source metadata with the logical receiver's checked loan.
    StandardReadinessSource {
        class: ClassId,
        stream: StandardIoStream,
        borrowed_from: LocalId,
    },
    InterfacePayload {
        class: ClassId,
        local: LocalId,
        transfer: bool,
    },
    /// Project the exact implementing payload inside its checked entry thunk.
    InterfaceReceiver {
        class: ClassId,
        receiver: LocalId,
        vtable: InterfaceVtableId,
        transfer: bool,
    },
    Local {
        class: ClassId,
        local: LocalId,
        transfer: bool,
    },
    Property {
        class: ClassId,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        class: ClassId,
        function: FunctionId,
        args: Vec<Rvalue>,
        return_borrow: Option<ReturnBorrow>,
        span: Span,
    },
    New {
        /// The source-visible result type after any implicit upcast.
        class: ClassId,
        /// The exact class whose storage and lifecycle are constructed.
        concrete_class: ClassId,
        properties: Vec<PropertyValue>,
        constructor: Option<FunctionId>,
        args: Vec<Rvalue>,
        span: Span,
    },
    NullableLocalAssumeNonNull {
        class: ClassId,
        local: LocalId,
        transfer: bool,
    },
    Coalesce {
        class: ClassId,
        left: Box<NullableClassExpression>,
        right: Box<ClassExpression>,
        transfer: bool,
    },
    CollectionIndex {
        index_span: Span,
        class: ClassId,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        transfer: bool,
    },
    MixedPayload {
        class: ClassId,
        mixed: LocalId,
        transfer: bool,
    },
    SharedPayload {
        class: ClassId,
        reference: Box<SharedReferenceExpression>,
    },
    SharedAccessPayload {
        class: ClassId,
        access: LocalId,
        writable: bool,
    },
}

impl ClassExpression {
    pub const fn without_upcasts(&self) -> &Self {
        match self {
            Self::Upcast { value, .. } => value.without_upcasts(),
            _ => self,
        }
    }

    pub fn static_receiver_class(&self) -> ClassId {
        match self {
            Self::Upcast { value, .. } => value.static_receiver_class(),
            _ => self.class(),
        }
    }

    pub const fn class(&self) -> ClassId {
        match self {
            Self::Upcast { class, .. }
            | Self::FileReadinessSource { class, .. }
            | Self::StandardReadinessSource { class, .. }
            | Self::InterfacePayload { class, .. }
            | Self::InterfaceReceiver { class, .. }
            | Self::Local { class, .. }
            | Self::Property { class, .. }
            | Self::Call { class, .. }
            | Self::New { class, .. }
            | Self::NullableLocalAssumeNonNull { class, .. }
            | Self::Coalesce { class, .. }
            | Self::CollectionIndex { class, .. }
            | Self::MixedPayload { class, .. }
            | Self::SharedPayload { class, .. }
            | Self::SharedAccessPayload { class, .. } => *class,
        }
    }

    pub const fn owned_temporary_class(&self) -> Option<ClassId> {
        match self {
            Self::Upcast { class, value } => match value.owned_temporary_class() {
                Some(_) => Some(*class),
                None => None,
            },
            Self::New { class, .. }
            | Self::Call {
                class,
                return_borrow:
                    None
                    | Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Retained,
                        ..
                    }),
                ..
            } => Some(*class),
            Self::Local {
                class,
                transfer: true,
                ..
            }
            | Self::InterfacePayload {
                class,
                transfer: true,
                ..
            }
            | Self::InterfaceReceiver {
                class,
                transfer: true,
                ..
            } => Some(*class),
            Self::FileReadinessSource { .. }
            | Self::StandardReadinessSource { .. }
            | Self::InterfaceReceiver {
                transfer: false, ..
            }
            | Self::InterfacePayload {
                transfer: false, ..
            }
            | Self::Local {
                transfer: false, ..
            }
            | Self::Property { .. }
            | Self::NullableLocalAssumeNonNull { .. }
            | Self::Coalesce { .. }
            | Self::CollectionIndex { .. }
            | Self::MixedPayload { .. }
            | Self::SharedPayload { .. }
            | Self::SharedAccessPayload { .. }
            | Self::Call {
                return_borrow:
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    }),
                ..
            } => None,
        }
    }

    pub const fn borrows_class_value(&self) -> bool {
        match self {
            Self::Upcast { value, .. } => value.borrows_class_value(),
            Self::InterfacePayload { transfer, .. }
            | Self::InterfaceReceiver { transfer, .. }
            | Self::Local { transfer, .. }
            | Self::NullableLocalAssumeNonNull { transfer, .. }
            | Self::Coalesce { transfer, .. }
            | Self::CollectionIndex { transfer, .. }
            | Self::MixedPayload { transfer, .. } => !*transfer,
            Self::FileReadinessSource { .. }
            | Self::StandardReadinessSource { .. }
            | Self::Property { .. }
            | Self::SharedPayload { .. }
            | Self::SharedAccessPayload { .. }
            | Self::Call {
                return_borrow:
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    }),
                ..
            } => true,
            Self::Call {
                return_borrow:
                    None
                    | Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Retained,
                        ..
                    }),
                ..
            }
            | Self::New { .. } => false,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct PropertyValue {
    pub property: PropertyId,
    pub source: PropertyValueSource,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum PropertyValueSource {
    Expression(Rvalue),
    ConstructorArgument(usize),
    ConstructorBody,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum ValueExpression {
    Integer(IntegerExpression),
    Float(FloatExpression),
    Bool(BoolExpression),
    Enum(EnumExpression),
    Inline(InlineValueExpression),
}

impl ValueExpression {
    pub const fn ty(&self) -> ScalarType {
        match self {
            Self::Integer(value) => ScalarType::Integer(value.ty()),
            Self::Float(value) => ScalarType::Float(value.ty()),
            Self::Bool(_) => ScalarType::Bool,
            Self::Enum(value) => ScalarType::Enum(value.enum_id()),
            Self::Inline(value) => ScalarType::Inline(value.ty()),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum InlineValueUseMode {
    Borrow,
    Copy,
    TransferOwnedCopy,
}

impl InlineValueUseMode {
    pub const fn owns_claim(self) -> bool {
        !matches!(self, Self::Borrow)
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum InlineValueExpression {
    /// Builds a one-word inline value from its bits: a `Duration` from its
    /// nanoseconds, a Term value from its packed fields.
    FromWord {
        ty: crate::inline_value::InlineValueType,
        word: Box<IntegerExpression>,
    },
    InterfaceReceiver {
        ty: crate::inline_value::InlineValueType,
        receiver: LocalId,
        vtable: InterfaceVtableId,
        transfer: bool,
    },
    /// Acquires an independent owned claim on the source's shared state.
    CancellationToken {
        ty: crate::inline_value::InlineValueType,
        source: LocalId,
        span: Span,
    },
    Use {
        ty: crate::inline_value::InlineValueType,
        operand: Operand,
        mode: InlineValueUseMode,
    },
    Call {
        ty: crate::inline_value::InlineValueType,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    Coalesce {
        ty: crate::inline_value::InlineValueType,
        left: Box<NullableScalarExpression>,
        right: Box<InlineValueExpression>,
    },
}

impl InlineValueExpression {
    pub const fn ty(&self) -> crate::inline_value::InlineValueType {
        match self {
            Self::FromWord { ty, .. }
            | Self::CancellationToken { ty, .. }
            | Self::InterfaceReceiver { ty, .. }
            | Self::Use { ty, .. }
            | Self::Call { ty, .. }
            | Self::Coalesce { ty, .. } => *ty,
        }
    }

    pub const fn owned_temporary(&self) -> bool {
        if !self.ty().requires_owned_cleanup() {
            return false;
        }
        match self {
            Self::InterfaceReceiver { transfer, .. } => *transfer,
            Self::Use { mode, .. } => mode.owns_claim(),
            Self::CancellationToken { .. } | Self::Call { .. } => true,
            Self::Coalesce { left, right, .. } => {
                (left.owned_inline_temporary()
                    || matches!(**left, NullableScalarExpression::Null(_)))
                    && right.owned_temporary()
            }
            Self::FromWord { .. } => false,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum EnumExpression {
    Use {
        enum_id: EnumId,
        operand: Operand,
    },
    Case(EnumValue),
    Call {
        enum_id: EnumId,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    Coalesce {
        enum_id: EnumId,
        left: Box<NullableScalarExpression>,
        right: Box<EnumExpression>,
    },
}

impl EnumExpression {
    pub const fn enum_id(&self) -> EnumId {
        match self {
            Self::Use { enum_id, .. }
            | Self::Call { enum_id, .. }
            | Self::Coalesce { enum_id, .. } => *enum_id,
            Self::Case(value) => value.enum_id,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum IntegerUnaryOp {
    Negate,
    BitwiseNot,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum IntegerBinaryOp {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    ShiftLeft,
    ShiftRight,
    BitwiseAnd,
    BitwiseXor,
    BitwiseOr,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
pub enum IntegerExpression {
    /// The bits of a one-word inline value, as `int64`.
    InlineWord(Box<InlineValueExpression>),
    /// `ForeignCall::lastSystemCode` (Decision 0148 section 16): the code
    /// the last capturing foreign call stored on this thread, as `int64`.
    LastSystemCode,
    Use {
        ty: IntegerType,
        operand: Operand,
    },
    Unary {
        ty: IntegerType,
        op: IntegerUnaryOp,
        operand: Box<IntegerExpression>,
        span: Span,
    },
    Binary {
        ty: IntegerType,
        op: IntegerBinaryOp,
        left: Box<IntegerExpression>,
        right: Box<IntegerExpression>,
        span: Span,
        right_span: Span,
    },
    /// A checked conversion to `ty`. `boundary` names the C boundary type
    /// (Decision 0148 section 5) the result stands for: `CLong::from`
    /// converts to the integer of `long`'s width on this target, and a value
    /// outside it fails with P1701 instead of P1109.
    Convert {
        ty: IntegerType,
        value: Box<IntegerExpression>,
        span: Span,
        value_span: Span,
        boundary: Option<crate::foreign::CBoundaryType>,
    },
    FloatToInt {
        value: Box<FloatExpression>,
        span: Span,
        value_span: Span,
    },
    Call {
        ty: IntegerType,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    Coalesce {
        ty: IntegerType,
        left: Box<NullableScalarExpression>,
        right: Box<IntegerExpression>,
    },
    EnumBacking {
        enum_id: EnumId,
        value: Box<EnumExpression>,
    },
    /// `WritableByteRegion::copyFrom`: copies the leading bytes of the
    /// readonly `source` region into the writable `destination` region and
    /// yields the count copied, the smaller of the two lengths.
    CopyRegion {
        destination: Box<Rvalue>,
        source: Box<Rvalue>,
        span: Span,
    },
    /// One call into the terminal layer. It yields the packed result that
    /// `doria_terminal::wire` defines and never fails as a call: the
    /// `Doria\Std\Term` source reads the status and raises the error.
    Terminal {
        call: TerminalCall,
        span: Span,
    },
}

/// The two terminal primitives (Decision 0140). Their operands are the
/// parameters of the intrinsic function that makes the call.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum TerminalCall {
    /// `int` operation selector and arguments, and the `string` text.
    Operate {
        operation: LocalId,
        first: LocalId,
        second: LocalId,
        text: LocalId,
    },
    /// The raw-mode generation, a `Doria\Std\Io\Wait`, and a nullable
    /// `CancellationToken`.
    AwaitEvent {
        generation: LocalId,
        wait: LocalId,
        cancellation: LocalId,
    },
}

impl PartialEq for IntegerExpression {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::InlineWord(left), Self::InlineWord(right)) => left == right,
            (Self::LastSystemCode, Self::LastSystemCode) => true,
            (
                Self::Use {
                    ty: left_ty,
                    operand: left,
                },
                Self::Use {
                    ty: right_ty,
                    operand: right,
                },
            ) => left_ty == right_ty && left == right,
            (
                Self::Unary {
                    ty: left_ty,
                    op: left_op,
                    operand: left,
                    ..
                },
                Self::Unary {
                    ty: right_ty,
                    op: right_op,
                    operand: right,
                    ..
                },
            ) => left_ty == right_ty && left_op == right_op && left == right,
            (
                Self::Binary {
                    ty: left_ty,
                    op: left_op,
                    left: left_left,
                    right: left_right,
                    ..
                },
                Self::Binary {
                    ty: right_ty,
                    op: right_op,
                    left: right_left,
                    right: right_right,
                    ..
                },
            ) => {
                left_ty == right_ty
                    && left_op == right_op
                    && left_left == right_left
                    && left_right == right_right
            }
            (
                Self::Convert {
                    ty: left_ty,
                    value: left,
                    boundary: left_boundary,
                    ..
                },
                Self::Convert {
                    ty: right_ty,
                    value: right,
                    boundary: right_boundary,
                    ..
                },
            ) => left_ty == right_ty && left == right && left_boundary == right_boundary,
            (Self::FloatToInt { value: left, .. }, Self::FloatToInt { value: right, .. }) => {
                left == right
            }
            (
                Self::Call {
                    ty: left_ty,
                    function: left_function,
                    args: left_args,
                    ..
                },
                Self::Call {
                    ty: right_ty,
                    function: right_function,
                    args: right_args,
                    ..
                },
            ) => left_ty == right_ty && left_function == right_function && left_args == right_args,
            (
                Self::Coalesce {
                    ty: left_ty,
                    left: left_left,
                    right: left_right,
                },
                Self::Coalesce {
                    ty: right_ty,
                    left: right_left,
                    right: right_right,
                },
            ) => left_ty == right_ty && left_left == right_left && left_right == right_right,
            (
                Self::EnumBacking {
                    enum_id: left_enum,
                    value: left,
                },
                Self::EnumBacking {
                    enum_id: right_enum,
                    value: right,
                },
            ) => left_enum == right_enum && left == right,
            (
                Self::CopyRegion {
                    destination: left_destination,
                    source: left_source,
                    ..
                },
                Self::CopyRegion {
                    destination: right_destination,
                    source: right_source,
                    ..
                },
            ) => left_destination == right_destination && left_source == right_source,
            (Self::Terminal { call: left, .. }, Self::Terminal { call: right, .. }) => {
                left == right
            }
            _ => false,
        }
    }
}

impl Eq for IntegerExpression {}

impl IntegerExpression {
    pub const fn ty(&self) -> IntegerType {
        match self {
            Self::Use { ty, .. }
            | Self::Unary { ty, .. }
            | Self::Binary { ty, .. }
            | Self::Convert { ty, .. }
            | Self::Call { ty, .. }
            | Self::Coalesce { ty, .. } => *ty,
            Self::FloatToInt { .. } | Self::InlineWord(_) | Self::LastSystemCode => {
                IntegerType::Int64
            }
            Self::EnumBacking { .. } | Self::CopyRegion { .. } | Self::Terminal { .. } => {
                IntegerType::Int64
            }
        }
    }

    pub const fn use_operand(ty: IntegerType, operand: Operand) -> Self {
        Self::Use { ty, operand }
    }

    pub const fn constant(value: IntegerValue) -> Self {
        Self::Use {
            ty: value.ty,
            operand: Operand::Scalar(ScalarValue::Integer(value)),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum FloatBinaryOp {
    Add,
    Subtract,
    Multiply,
    Divide,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum FloatExpression {
    Use {
        ty: FloatType,
        operand: Operand,
    },
    Negate {
        ty: FloatType,
        operand: Box<FloatExpression>,
    },
    Binary {
        ty: FloatType,
        op: FloatBinaryOp,
        left: Box<FloatExpression>,
        right: Box<FloatExpression>,
    },
    IntToFloat {
        value: Box<IntegerExpression>,
    },
    Call {
        ty: FloatType,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    Coalesce {
        ty: FloatType,
        left: Box<NullableScalarExpression>,
        right: Box<FloatExpression>,
    },
}

impl FloatExpression {
    pub const fn ty(&self) -> FloatType {
        match self {
            Self::Use { ty, .. }
            | Self::Negate { ty, .. }
            | Self::Binary { ty, .. }
            | Self::Call { ty, .. }
            | Self::Coalesce { ty, .. } => *ty,
            Self::IntToFloat { .. } => FloatType::Float64,
        }
    }

    pub const fn constant(value: FloatValue) -> Self {
        Self::Use {
            ty: value.ty,
            operand: Operand::Scalar(ScalarValue::Float(value)),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum StringExpression {
    Literal(String),
    /// A read of a named string constant. `value` is the constant's value,
    /// which every backend uses; PHP output writes the constant's name.
    Constant {
        constant: ConstantId,
        value: String,
    },
    Local(LocalId),
    NullableLocalAssumeNonNull(LocalId),
    Property {
        object: LocalId,
        property: PropertyId,
    },
    ErrorMessage(Box<InterfaceValue>),
    Static(StaticId),
    Concat(Vec<StringExpression>),
    Display(ValueExpression),
    Call {
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    Format(Box<FormatExpression>),
    Coalesce {
        left: Box<NullableStringExpression>,
        right: Box<StringExpression>,
    },
    CollectionIndex {
        index_span: Span,
        collection: LocalId,
        index: Box<Rvalue>,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        remove: bool,
    },
    CollectionKeyAt {
        index_span: Span,
        collection: LocalId,
        offset: Box<Rvalue>,
    },
    MixedPayload(LocalId),
    Intrinsic(Box<StringIntrinsicCall>),
    EnumBacking {
        enum_id: EnumId,
        value: Box<EnumExpression>,
    },
}

impl StringExpression {
    pub const fn is_borrowed_place(&self) -> bool {
        matches!(
            self,
            Self::Local(_)
                | Self::NullableLocalAssumeNonNull(_)
                | Self::Property { .. }
                | Self::ErrorMessage(_)
                | Self::Static(_)
                | Self::MixedPayload(_)
        )
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableStringExpression {
    Null,
    String(StringExpression),
    Local(LocalId),
    Property {
        object: LocalId,
        property: PropertyId,
    },
    Static(StaticId),
    /// `read_line(string $prompt = ""): ?string`.
    ///
    /// One canonical operation owns the complete ordering contract: the prompt is
    /// evaluated exactly once, written to stdout with no added characters, stdout
    /// is flushed, and only then is one line read. The zero-argument source form
    /// lowers to the canonical empty-string prompt, so there is no second
    /// operation and no overload pair.
    ReadLine {
        prompt: Box<StringExpression>,
        prompt_span: Span,
    },
    Call {
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    NullSafeProperty {
        object: Box<NullableClassExpression>,
        property: PropertyId,
    },
    NullSafeCall {
        object: Box<NullableClassExpression>,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    EnumBacking {
        enum_id: EnumId,
        value: Box<NullableScalarExpression>,
    },
    Coalesce {
        left: Box<NullableStringExpression>,
        right: Box<NullableStringExpression>,
    },
    DictionaryGet {
        index_span: Span,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
    },
    Intrinsic(Box<StringIntrinsicCall>),
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum NullableClassExpression {
    Null(ClassId),
    Class(ClassExpression),
    Upcast {
        class: ClassId,
        value: Box<NullableClassExpression>,
    },
    SharedPayload {
        class: ClassId,
        reference: Box<NullableSharedReferenceExpression>,
    },
    Local {
        class: ClassId,
        local: LocalId,
        transfer: bool,
    },
    Property {
        class: ClassId,
        object: LocalId,
        property: PropertyId,
    },
    Call {
        class: ClassId,
        function: FunctionId,
        args: Vec<Rvalue>,
        return_borrow: Option<ReturnBorrow>,
        span: Span,
    },
    NullSafeProperty {
        class: ClassId,
        object: Box<NullableClassExpression>,
        property: PropertyId,
    },
    NullSafeCall {
        class: ClassId,
        object: Box<NullableClassExpression>,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
        return_borrow: Option<ReturnBorrow>,
    },
    Coalesce {
        class: ClassId,
        left: Box<NullableClassExpression>,
        right: Box<NullableClassExpression>,
        transfer: bool,
    },
    DictionaryGet {
        index_span: Span,
        class: ClassId,
        collection: LocalId,
        key: Box<Rvalue>,
        access: NullableCollectionAccess,
    },
}

impl NullableClassExpression {
    pub const fn without_upcasts(&self) -> &Self {
        match self {
            Self::Upcast { value, .. } => value.without_upcasts(),
            _ => self,
        }
    }

    pub fn static_receiver_class(&self) -> ClassId {
        match self {
            Self::Upcast { value, .. } => value.static_receiver_class(),
            Self::Class(value) => value.static_receiver_class(),
            _ => self.class(),
        }
    }

    pub const fn class(&self) -> ClassId {
        match self {
            Self::Null(class)
            | Self::Upcast { class, .. }
            | Self::SharedPayload { class, .. }
            | Self::Local { class, .. }
            | Self::Property { class, .. }
            | Self::Call { class, .. }
            | Self::NullSafeProperty { class, .. }
            | Self::NullSafeCall { class, .. }
            | Self::Coalesce { class, .. }
            | Self::DictionaryGet { class, .. } => *class,
            Self::Class(value) => value.class(),
        }
    }

    pub const fn owned_temporary_class(&self) -> Option<ClassId> {
        match self {
            Self::Upcast { class, value } => match value.owned_temporary_class() {
                Some(_) => Some(*class),
                None => None,
            },
            Self::Class(value) => value.owned_temporary_class(),
            Self::Local {
                class,
                transfer: true,
                ..
            } => Some(*class),
            Self::Call {
                class,
                return_borrow:
                    None
                    | Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Retained,
                        ..
                    }),
                ..
            }
            | Self::NullSafeCall {
                class,
                return_borrow:
                    None
                    | Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Retained,
                        ..
                    }),
                ..
            } => Some(*class),
            Self::Null(_)
            | Self::SharedPayload { .. }
            | Self::Local {
                transfer: false, ..
            }
            | Self::Property { .. }
            | Self::Call {
                return_borrow:
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    }),
                ..
            }
            | Self::NullSafeProperty { .. }
            | Self::Coalesce { .. }
            | Self::DictionaryGet { .. }
            | Self::NullSafeCall {
                return_borrow:
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    }),
                ..
            } => None,
        }
    }

    pub const fn borrows_class_value(&self) -> bool {
        match self {
            Self::Upcast { value, .. } => value.borrows_class_value(),
            Self::Class(value) => value.borrows_class_value(),
            Self::Local { transfer, .. } | Self::Coalesce { transfer, .. } => !*transfer,
            Self::Property { .. }
            | Self::SharedPayload { .. }
            | Self::NullSafeProperty { .. }
            | Self::Call {
                return_borrow:
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    }),
                ..
            }
            | Self::NullSafeCall {
                return_borrow:
                    Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Value,
                        ..
                    }),
                ..
            } => true,
            Self::DictionaryGet { access, .. } => !access.removes_element(),
            Self::Null(_)
            | Self::Call {
                return_borrow:
                    None
                    | Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Retained,
                        ..
                    }),
                ..
            }
            | Self::NullSafeCall {
                return_borrow:
                    None
                    | Some(ReturnBorrow {
                        kind: ReturnBorrowKind::Retained,
                        ..
                    }),
                ..
            } => false,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum FormatArgument {
    Value(ValueExpression),
    String(StringExpression),
    ClassDisplay(StringExpression),
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct FormatExpression {
    pub pieces: Vec<FormatPiece>,
    pub arguments: Vec<FormatArgument>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum BoolExpression {
    CancellationRequested {
        source: LocalId,
    },
    NominalIs {
        local: LocalId,
        target: Type,
    },
    Use {
        operand: Operand,
    },
    Compare {
        op: CompareOp,
        left: Box<ValueExpression>,
        right: Box<ValueExpression>,
    },
    StringCompare {
        op: CompareOp,
        left: Box<StringExpression>,
        right: Box<StringExpression>,
    },
    NullableStringCompare {
        op: CompareOp,
        left: Box<NullableStringExpression>,
        right: Box<NullableStringExpression>,
    },
    ClassIdentityCompare {
        op: CompareOp,
        class: ClassId,
        left: LocalId,
        right: LocalId,
    },
    NullableScalarIsPresent(Box<NullableScalarExpression>),
    NullableClassIsPresent(Box<NullableClassExpression>),
    /// Tests the dynamic class carried by `value` against `target`, including
    /// descendant matches. A null carrier never matches.
    ClassIs {
        value: Box<NullableClassExpression>,
        target: ClassId,
    },
    NullableCollectionIsPresent(Box<NullableCollectionExpression>),
    NullableByteRegionIsPresent(Box<NullableRegionExpression>),
    NullableSharedReferenceIsPresent(Box<NullableSharedReferenceExpression>),
    NullableWeakReferenceIsPresent(Box<NullableWeakReferenceExpression>),
    NullableWritableSharedReferenceIsPresent(Box<NullableWritableSharedReferenceExpression>),
    NullableWritableWeakReferenceIsPresent(Box<NullableWritableWeakReferenceExpression>),
    NullableSharedReferenceAccessIsPresent(Box<NullableSharedReferenceAccessExpression>),
    NullableMixedIsPresent(Box<NullableMixedExpression>),
    NullableErrorIsPresent(Box<NullableInterfaceExpression>),
    NullablePayloadEnumIsPresent(Box<NullablePayloadEnumExpression>),
    NullableForeignAggregateIsPresent(Box<NullableForeignAggregateExpression>),
    NullableFunctionIsPresent(Box<NullableFunctionExpression>),
    PayloadEnumCompare {
        op: CompareOp,
        left: Box<PayloadEnumExpression>,
        right: Box<PayloadEnumExpression>,
    },
    PayloadEnumIsCase {
        local: LocalId,
        ty: PayloadEnumType,
        case: EnumCaseId,
        nullable: bool,
    },
    NullablePayloadEnumCompare {
        op: CompareOp,
        left: Box<NullablePayloadEnumExpression>,
        right: Box<NullablePayloadEnumExpression>,
    },
    Not(Box<BoolExpression>),
    Binary {
        op: BoolBinaryOp,
        left: Box<BoolExpression>,
        right: Box<BoolExpression>,
    },
    Call {
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    Coalesce {
        left: Box<NullableScalarExpression>,
        right: Box<BoolExpression>,
    },
    CollectionHas {
        collection: LocalId,
        value: Box<Rvalue>,
        op: CollectionMembershipOp,
    },
    CollectionIsEmpty {
        collection: LocalId,
    },
    CollectionEqual {
        left: LocalId,
        right: LocalId,
    },
    MixedIs {
        mixed: Box<MixedExpression>,
        tag: MixedTag,
    },
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum CollectionMembershipOp {
    Contains,
    ContainsValue,
    Add,
    Remove,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum BoolBinaryOp {
    And,
    Or,
    Xor,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum Statement {
    /// Restores the authored statement site after nested expression evaluation.
    SetDiagnosticSite {
        span: Span,
    },
    /// Configures a call-scoped group slot; this never submits native I/O.
    CompletePendingRequest {
        request: LocalId,
        outcome: LocalId,
        span: Span,
    },
    /// Ends a borrowed descriptor's lexical lifetime without dropping storage.
    EndBorrow {
        local: LocalId,
    },
    /// Writes byte `index` of the writable byte region `region`. An element
    /// of a typed array region is written with `AssignCollectionIndex`.
    AssignRegionIndex {
        region: LocalId,
        index: Rvalue,
        value: Rvalue,
        index_span: Span,
    },
    /// `WritableByteRegion::copyWithin`: moves `length` bytes from `offset`
    /// to `destination` inside the writable region local. Both ranges are
    /// bounds-checked (P1304), source first; they may overlap.
    CopyWithinByteRegion {
        region: LocalId,
        offset: Rvalue,
        length: Rvalue,
        destination: Rvalue,
        span: Span,
    },
    CoreCollection {
        collection: LocalId,
        operation: CoreCollectionOperation,
    },
    AdvanceCollectionIterator {
        receiver: LocalId,
        vtable: InterfaceVtableId,
    },
    /// Makes closure environment fields available through ordinary local IDs
    /// in a synthetic closure function. Borrowed fields remain stable places;
    /// owned fields transfer into owned locals for the invocation.
    BindClosureEnvironment {
        environment: LocalId,
        bindings: Vec<(ClosureEnvironmentFieldId, LocalId)>,
    },
    AssignLocal {
        target: LocalId,
        value: Rvalue,
    },
    /// Evaluates `value` once, then initializes every target from left to right.
    /// Validation restricts this to Copy values and nullable move-type `null`.
    AssignLocalGroup {
        targets: Vec<LocalId>,
        value: Rvalue,
    },
    BindPayloadEnumFields {
        source: LocalId,
        ty: PayloadEnumType,
        case: EnumCaseId,
        nullable: bool,
        mode: MatchBindingMode,
        targets: Vec<LocalId>,
    },
    /// Validation-only identity for a lowered match result. Backends execute the
    /// explicit CFG and ignore this statement after shared validation; a
    /// backend that emits structured code reads the function's
    /// `StructurePlan`.
    MatchResultPlan {
        scrutinee: LocalId,
        mode: MatchOwnershipMode,
        result: LocalId,
        arms: Vec<MatchArmPlan>,
        merge: BlockId,
        error_exit: Option<ConditionalErrorExit>,
    },
    /// Validation-only identity for source control flow that lowers to ordinary
    /// blocks and branches. Backends execute the CFG and ignore this statement;
    /// a backend that emits structured code reads the function's
    /// `StructurePlan`.
    ControlFlowPlan(ControlFlowPlan),
    EchoStringLiteral(String),
    EchoString(StringExpression),
    CallVoid {
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    CallBorrowed {
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    CallNullSafe {
        object: NullableClassExpression,
        function: FunctionId,
        args: Vec<Rvalue>,
        span: Span,
    },
    Printf(FormatExpression),
    WriteStderr(StringExpression),
    AssignProperty {
        object: LocalId,
        property: PropertyId,
        value: Rvalue,
        kind: PropertyWriteKind,
        span: Span,
    },
    AssignStatic {
        target: StaticId,
        value: Rvalue,
    },
    DropClass {
        local: LocalId,
        class: ClassId,
        /// False only after a field take consumed the receiver: its own
        /// destructor does not run; ancestors have none.
        runs_destructor: bool,
    },
    /// Cleans a failed constructor's own initialized fields, then its completed
    /// parent phases. The incomplete phase has no destructor; the allocating
    /// CheckedConstruct caller remains responsible for freeing storage.
    CleanupConstructorPhase {
        object: LocalId,
        class: ClassId,
    },
    DropSharedReference {
        local: LocalId,
        payload: SharedPayload,
    },
    DropWeakReference {
        local: LocalId,
        payload: SharedPayload,
    },
    DropWritableSharedReference {
        local: LocalId,
        payload: SharedPayload,
    },
    DropWritableWeakReference {
        local: LocalId,
        payload: SharedPayload,
    },
    DropSharedReferenceAccess {
        local: LocalId,
        payload: SharedPayload,
        writable: bool,
    },
    DropString {
        local: LocalId,
    },
    DropMixed {
        local: LocalId,
    },
    EnsureErrorOrigin {
        error: LocalId,
        origin: ErrorOriginId,
    },
    ExtractErrorObject {
        target: LocalId,
        error: LocalId,
        descriptor: ErrorDescriptorId,
    },
    /// Moves an owned stored field out of a consumed receiver and leaves its
    /// slot vacated. Lowering destroys the receiver immediately afterwards.
    TakeProperty {
        target: LocalId,
        object: LocalId,
        property: crate::class_layout::PropertyId,
    },
    DropError {
        local: LocalId,
    },
    CollectionAdd {
        span: Span,
        collection: LocalId,
        value: Rvalue,
        index: Option<Rvalue>,
        op: CollectionMutationOp,
    },
    CollectionSet {
        index_span: Span,
        collection: LocalId,
        key: Rvalue,
        value: Rvalue,
    },
    /// Replaces the element of `collection` at `index` with `value`, which
    /// the collection then owns, and drops the element it held.
    /// `collection` may be a writable typed array region
    /// ([`Type::element_collection`]).
    AssignCollectionIndex {
        index_span: Span,
        collection: LocalId,
        index: Rvalue,
        /// True when `index` is a position in the collection rather than a key.
        positional: bool,
        value: Rvalue,
    },
    CollectionClear {
        collection: LocalId,
        collection_type: CollectionTypeId,
    },
    DropCollection {
        local: LocalId,
        collection: CollectionTypeId,
    },
    DropPayloadEnum {
        local: LocalId,
        ty: PayloadEnumType,
        nullable: bool,
    },
    DropInlineValue {
        local: LocalId,
        ty: crate::inline_value::InlineValueType,
        nullable: bool,
    },
    DropFunction {
        local: LocalId,
        function_type: FunctionTypeId,
        nullable: bool,
    },
    /// One pointer operation (Decision 0148 section 4), assigning its
    /// result, if it has one, to `target`. `span` is the operation's
    /// source, where a misaligned access (P1702) or an address that
    /// leaves the address space (P1703) panics.
    Pointer {
        target: Option<LocalId>,
        operation: PointerOperation,
        span: Span,
    },
    /// A call into C (Decision 0148 sections 12, 14 and 15), passing
    /// `args` by copy and assigning its result, if it has one, to
    /// `target`. A call of the symbol an extern declaration binds is the
    /// whole body of the declaration's MIR function, so every Doria call of
    /// a declaration reaches C through the ordinary call path. A call of a
    /// C function pointer value is a statement of the function that calls
    /// it.
    ForeignCall {
        function: Box<ForeignFunction>,
        args: Vec<LocalId>,
        target: Option<LocalId>,
        span: Span,
    },
    /// One field access of the foreign struct or union at `aggregate`
    /// (Decision 0148 section 6): the field, or the nested field, whose C
    /// layout starts `offset` bytes into the aggregate. A union member
    /// starts at offset zero, so reading one reads the bytes written last
    /// through any member.
    ForeignField {
        aggregate: InlinePlace,
        offset: u64,
        access: ForeignFieldAccess,
        span: Span,
    },
    /// Points the pointer local `target` at `size` zero-filled bytes of the
    /// companion entry's own frame, aligned to `align`: a host operation's
    /// argument or result record. Only companion entries
    /// (`CompanionRegion::entry`) contain it.
    HostRecord {
        target: LocalId,
        size: u64,
        align: u64,
    },
    /// Moves `slot`'s value between the record the pointer local `record`
    /// addresses and the slot's local (Decision 0148 section 23). Only
    /// companion entries contain it.
    RegionSlot {
        record: LocalId,
        slot: CompanionSlot,
        access: SlotAccess,
    },
    /// `host->call(host, operation, arguments, results)` through the
    /// `DrRegionHostV1` the pointer local `host` addresses, or, when `host`
    /// is `None`, the host attached at load, which a callback entry calls
    /// since C passes it none; an absent record passes a null pointer. In
    /// version 1 every operation returns status 0, and a panic on the host
    /// never returns. Only companion entries contain it.
    CallHost {
        host: Option<LocalId>,
        operation: u32,
        arguments: Option<LocalId>,
        results: Option<LocalId>,
    },
}

/// What a `Statement::ForeignField` does. The field's type is the type of
/// `target` or of `value`.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum ForeignFieldAccess {
    /// Copies the field into `target`.
    Read { target: LocalId },
    /// Stores `value` into the field. For a fixed-length array field `T[N]`
    /// (Decision 0148 section 6, amended 2026-11-17), `copied_elements` is
    /// `Some(N)` and `value` is a readonly typed array region whose `N`
    /// elements are copied, as `ForeignFieldValue::copied_elements` at
    /// construction; another length panics with P1704.
    Write {
        value: Rvalue,
        copied_elements: Option<u64>,
    },
    /// A fixed-length array field `T[N]` as a typed array region of its
    /// `length` elements (section 6), assigned to `target`. The region
    /// borrows the aggregate; checking keeps the aggregate in place.
    Region { target: LocalId, length: u64 },
}

/// A C function as a foreign call reaches it: how the call finds it and
/// its C signature over MIR types.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq, Hash)]
pub struct ForeignFunction {
    pub callee: ForeignCallee,
    /// `#[CaptureSystemCode(source)]` (section 16): the code read
    /// immediately after the call, before any other code runs.
    pub system_code: Option<crate::foreign::SystemCodeSource>,
    pub parameters: Vec<Type>,
    /// `None` for `void`.
    pub return_type: Option<Type>,
    /// `Some(n)` for a variadic binding with `n` fixed parameters.
    pub fixed_parameters: Option<usize>,
}

/// Where a foreign call finds its C function.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq, Hash)]
pub enum ForeignCallee {
    /// The symbol an extern declaration binds, in the `#[Library]` logical
    /// library `library`; `None` is the platform C runtime (section 15).
    Symbol {
        symbol: String,
        library: Option<String>,
    },
    /// The C function pointer value (section 12) this pointer local holds.
    Pointer(LocalId),
}

impl ForeignFunction {
    /// The C layout of each parameter and of the result, which
    /// [`crate::native_abi::c_abi::classify`] takes. `None` when a type has
    /// no C form a foreign call carries.
    pub fn c_signature(
        &self,
        aggregates: &[ForeignAggregateDefinition],
        target: crate::c_layout::CTarget,
    ) -> Option<(Vec<crate::c_layout::CType>, Option<crate::c_layout::CType>)> {
        let parameters = self
            .parameters
            .iter()
            .map(|ty| foreign_c_type(*ty, aggregates, target))
            .collect::<Option<Vec<_>>>()?;
        let return_type = match self.return_type {
            Some(ty) => Some(foreign_c_type(ty, aggregates, target)?),
            None => None,
        };
        Some((parameters, return_type))
    }
}

/// The C layout of a MIR value that crosses the C boundary: a scalar with a
/// C layout, a pointer, whose null is address zero, or a foreign struct or
/// union with the layout its definition records.
pub fn foreign_c_type(
    ty: Type,
    aggregates: &[ForeignAggregateDefinition],
    target: crate::c_layout::CTarget,
) -> Option<crate::c_layout::CType> {
    use crate::c_layout::{CScalar, CType};
    if let Type::ForeignAggregate(aggregate) = ty {
        let definition = aggregates.get(aggregate.id.0)?;
        return (definition.ty() == aggregate).then(|| CType::Record(definition.layout.clone()));
    }
    let scalar = match ty {
        Type::Scalar(ScalarType::Integer(integer)) => CScalar::Integer {
            bytes: (integer.bit_width() / 8) as u8,
            signed: integer.is_signed(),
        },
        Type::Scalar(ScalarType::Float(float)) => CScalar::Float {
            bytes: (float.bit_width() / 8) as u8,
        },
        Type::Scalar(ScalarType::Bool) => CScalar::Bool,
        Type::Scalar(ScalarType::Inline(crate::inline_value::InlineValueType::Pointer))
        | Type::NullableScalar(ScalarType::Inline(crate::inline_value::InlineValueType::Pointer)) => {
            CScalar::Pointer
        }
        _ => return None,
    };
    debug_assert_eq!(target.pointer_bytes(), 8);
    Some(CType::Scalar(scalar))
}

/// What a `Statement::Pointer` does. Every pointer is the inline pointer
/// value of the local it names; `ty` is what the C layout reads or writes:
/// a scalar, aligned to its size, or a foreign struct or union, aligned as
/// its layout is (`native_abi::pointee_layout`).
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum PointerOperation {
    /// `read` and `readUnaligned`: the value of type `ty` at the address.
    Read {
        pointer: LocalId,
        ty: Type,
        aligned: bool,
    },
    /// `write` and `writeUnaligned`: stores `value` of type `ty`.
    Write {
        pointer: LocalId,
        value: Rvalue,
        aligned: bool,
    },
    /// `offset` (`scale` is the pointee's size) and `byteOffset` (`scale`
    /// is 1): the pointer `count * scale` bytes away.
    Offset {
        pointer: LocalId,
        count: IntegerExpression,
        scale: u64,
    },
    /// `$pointer->address`, as `uint64`.
    Address { pointer: LocalId },
    /// `Pointer::fromAddress`: `?Pointer`, absent for address zero.
    FromAddress { address: IntegerExpression },
    /// `Pointer::to($place)` and `WritablePointer::to($place)`: the address
    /// of `place` (for a local, its own storage or the place it borrows),
    /// `offset` bytes in: zero for the whole value, a field's offset for a
    /// field of a foreign struct or union. Checking pins that place, or the
    /// value containing it, for the enclosing unsafe context.
    AddressOf { place: InlinePlace, offset: u64 },
    /// `$region->pointer` and `$region->writablePointer` (section 7): the
    /// address of the first element of the region local `region`. An empty
    /// region may have no storage; its pointer is then `align`, a non-null
    /// address aligned for the element, which must not be dereferenced.
    /// Checking pins the region's storage for the enclosing unsafe context.
    RegionData { region: LocalId, align: u64 },
    /// `$text->pointer` on a `CString` or `Utf16String` local (section 9):
    /// the address of its buffer's first code unit. Checking pins the value
    /// for the enclosing unsafe context.
    ForeignStringData { string: LocalId },
    /// `String::fromCString` and `String::fromUtf16`: the `?string` the
    /// NUL-terminated text at `pointer` holds, absent when it is not valid
    /// Unicode.
    ReadForeignString {
        pointer: LocalId,
        encoding: crate::foreign::ForeignStringEncoding,
    },
    /// The name of a C-callable Doria function as a value (section 12): the
    /// address of the C entry of `function`, one of `Program::c_entries`,
    /// as a C function pointer.
    CEntryAddress { function: FunctionId },
    /// The memory `ByteRegion::fromPointer($owner, $pointer, $length)` and
    /// its three siblings view (section 10): `pointer` itself, once
    /// `length` elements of `stride` bytes from it are a range. A pointer
    /// not a multiple of `align`, the element's C alignment, panics with
    /// P1702; a negative length or a range past the end of the address
    /// space panics with P1703. [`RegionExpression::Foreign`] forms the
    /// region.
    ForeignRange {
        pointer: LocalId,
        length: IntegerExpression,
        stride: u64,
        align: u64,
    },
    /// `Handle::create(take $value)` and `$reference->toHandle()` (section
    /// 11): the handle that holds `value`, an owned class value or a shared
    /// reference whose ownership moves into the handle. A one-word value
    /// is its own handle and a two-word carrier is boxed
    /// ([`Program::handle_carrier`]).
    CreateHandle { value: Rvalue },
    /// `Handle::reclaim`, the shared references' `reclaim` (`reclaim`), and
    /// every `borrow`: the value of type `ty` the handle local `handle`
    /// holds. A reclaimed value is owned again and a boxed carrier's box is
    /// released; a borrowed one is lent, and the handle keeps it.
    FromHandle {
        handle: LocalId,
        ty: Type,
        reclaim: bool,
    },
}

impl PointerOperation {
    /// The pointer local the operation reads, if any.
    pub const fn pointer(&self) -> Option<LocalId> {
        match self {
            Self::Read { pointer, .. }
            | Self::Write { pointer, .. }
            | Self::Offset { pointer, .. }
            | Self::Address { pointer }
            | Self::ReadForeignString { pointer, .. }
            | Self::ForeignRange { pointer, .. }
            | Self::FromHandle {
                handle: pointer, ..
            } => Some(*pointer),
            Self::FromAddress { .. }
            | Self::AddressOf { .. }
            | Self::RegionData { .. }
            | Self::ForeignStringData { .. }
            | Self::CEntryAddress { .. }
            | Self::CreateHandle { .. } => None,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum PropertyWriteKind {
    Initialize,
    /// A declaration initializer replaces the parent phase's shared backing
    /// value. Unlike an ordinary write, this also admits readonly backing.
    InitializeOverride,
    Replace,
    InitializeOrReplace,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum FileControlOperation {
    SynchronizeData,
    SynchronizeMetadata,
    SetLength {
        length: LocalId,
    },
    Seek {
        offset: LocalId,
        origin: LocalId,
    },
    Position,
    Length,
    /// Waits for the whole-file lock in `FileLockMode` `mode`.
    Lock {
        mode: LocalId,
    },
    /// Acquires without waiting; the bool result is false on contention.
    TryLock {
        mode: LocalId,
    },
    /// Explicit release by the holding guard.
    Unlock,
    /// Best-effort release while the holding guard is destroyed.
    AbandonLock,
    /// Closes a child's input pipe; the owner stays, later writes are Closed.
    CloseInput,
}

impl FileControlOperation {
    pub fn tag(&self) -> u8 {
        match self {
            Self::SynchronizeData => 1,
            Self::SynchronizeMetadata => 2,
            Self::SetLength { .. } => 6,
            Self::Seek { .. } => 3,
            Self::Position => 4,
            Self::Length => 5,
            Self::Lock { .. } => 7,
            Self::TryLock { .. } => 8,
            Self::Unlock => 9,
            Self::AbandonLock => 10,
            Self::CloseInput => 11,
        }
    }

    pub fn result_type(&self) -> Option<Type> {
        match self {
            Self::Seek { .. } | Self::Position | Self::Length => Some(Type::Scalar(
                ScalarType::Integer(crate::types::IntegerType::Int64),
            )),
            Self::TryLock { .. } => Some(Type::Scalar(ScalarType::Bool)),
            Self::SynchronizeData
            | Self::SynchronizeMetadata
            | Self::SetLength { .. }
            | Self::Lock { .. }
            | Self::Unlock
            | Self::AbandonLock
            | Self::CloseInput => None,
        }
    }

    /// A lock's release goes through the guard's exclusive loan or owned file,
    /// so it is not a Doria-visible write of the file value.
    pub fn requires_writable_file(&self) -> bool {
        !matches!(
            self,
            Self::Position | Self::Length | Self::Unlock | Self::AbandonLock
        )
    }

    /// The enum operand passed as the runtime's `origin` byte, with the enum's
    /// canonical name and cases in tag order.
    pub fn enum_argument(&self) -> Option<(LocalId, &'static str, &'static [&'static str])> {
        match self {
            Self::Seek { origin, .. } => Some((
                *origin,
                "Doria\\Std\\Io\\SeekOrigin",
                &["Start", "Current", "End"],
            )),
            Self::Lock { mode } | Self::TryLock { mode } => Some((
                *mode,
                "Doria\\Std\\Io\\FileLockMode",
                &["Shared", "Exclusive"],
            )),
            _ => None,
        }
    }

    pub fn integer_argument(&self) -> Option<LocalId> {
        match self {
            Self::Seek { offset, .. } => Some(*offset),
            Self::SetLength { length } => Some(*length),
            _ => None,
        }
    }
}

/// Canonical non-owning devices. This is private compiler transport, independent
/// of the deferred source-level declarations used to obtain standard views.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum StandardIoStream {
    Input,
    Output,
    Error,
}

impl StandardIoStream {
    pub const fn is_input(self) -> bool {
        matches!(self, Self::Input)
    }

    pub const fn runtime_tag(self) -> u8 {
        match self {
            Self::Input => 0,
            Self::Output => 1,
            Self::Error => 2,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum CheckedIoOperation {
    /// Observes one result without consuming the owner or releasing its loans.
    ObserveTransferGroup {
        group: LocalId,
        wait: LocalId,
        outcome: PayloadEnumType,
    },
    /// Reuses one observed operation over its original retained buffer.
    ResubmitTransfer {
        group: LocalId,
        key: LocalId,
        reading: bool,
        offset: LocalId,
        length: LocalId,
    },
    TransferGroupReadRegion {
        group: LocalId,
        key: LocalId,
    },
    /// Consumes configuration on both edges. Success retains the set's
    /// exclusive loan and all loans inherited from the plan until group cleanup.
    BeginTransferGroup {
        class: ClassId,
        set: LocalId,
        plan: LocalId,
        /// Call-only nullable Copy inputs; the runtime retains state, not loans.
        deadline: LocalId,
        cancellation: LocalId,
    },
    /// Readonly metadata lookup. The Copy key retains no plan or region loan.
    TransferPlanKey {
        plan: LocalId,
        position: LocalId,
        key: crate::inline_value::InlineValueType,
    },
    /// Configuration only. Append consumes the old owner on either edge,
    /// forwarding its retained loans only into a successful replacement.
    ConfigureTransferPlan {
        class: ClassId,
        previous: Option<LocalId>,
        key: LocalId,
        region: LocalId,
        reading: bool,
    },
    /// Adds a watch to a plan (Decision 0140). The plan retains a shared loan of
    /// `source`; only `identity`, its one-word `WatchSource`, reaches the runtime.
    /// Append consumes `previous` on either edge, like `ConfigureTransferPlan`.
    WatchTransferPlan {
        class: ClassId,
        previous: Option<LocalId>,
        source: LocalId,
        identity: LocalId,
    },
    /// Arms a watch again after its `Ready` was fetched.
    ResubmitWatch {
        group: LocalId,
        key: LocalId,
    },
    NewReadinessSet {
        class: ClassId,
    },
    /// Obtains the stream's nominal readiness getter before consuming the
    /// original complete value. Getter failure and admission both resolve take.
    RegisterReadinessStream {
        set: LocalId,
        stream: LocalId,
        key: crate::inline_value::InlineValueType,
    },
    UnregisterReadinessStream {
        set: LocalId,
        key: LocalId,
        stream_type: Type,
    },
    BorrowReadinessStream {
        set: LocalId,
        key: LocalId,
        stream_type: Type,
        writable: bool,
    },
    PendingRequestOutcome {
        request: LocalId,
        outcome: PayloadEnumType,
    },
    /// Selects the current native leaf and storage without submitting I/O.
    /// Source resolution and configuration preserve ordinary checked failures.
    PreparePendingFile {
        file: LocalId,
        request: LocalId,
        region: LocalId,
    },
    PreparePendingStandard {
        stream: StandardIoStream,
        request: LocalId,
        region: LocalId,
    },
    OpenOwnedFile {
        path: StringExpression,
        class: ClassId,
        creation: Option<LocalId>,
        mode: Option<LocalId>,
    },
    ReadOwnedFile {
        file: LocalId,
        destination: LocalId,
        outcome: PayloadEnumType,
    },
    WriteOwnedFile {
        file: LocalId,
        source: LocalId,
        outcome: PayloadEnumType,
    },
    /// One best-effort transfer over the intrinsic device owner. The borrowed
    /// region and inline outcome add no device handle, buffer or close claim.
    TransferStandardBytes {
        stream: StandardIoStream,
        region: LocalId,
        outcome: PayloadEnumType,
    },
    CloseOwnedFile {
        file: LocalId,
    },
    ControlOwnedFile {
        file: LocalId,
        control: FileControlOperation,
    },
    /// A runtime operation of the internal `ChildProcess` owner. `process` is
    /// the receiver of every operation except launch; `arguments` are the
    /// intrinsic's other parameters in declaration order; `class` is the
    /// class a launch or pipe take creates.
    Process {
        operation: crate::compiler_known_stream::ProcessFunction,
        process: Option<LocalId>,
        arguments: Vec<LocalId>,
        class: Option<ClassId>,
    },
    ReadLine {
        prompt: StringExpression,
    },
    ReadFile {
        path: StringExpression,
        bytes: bool,
    },
    ReadStdinBytes,
    WriteFile {
        path: StringExpression,
        contents: IoContents,
        append: bool,
    },
    WriteStream {
        contents: IoContents,
        stderr: bool,
    },
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum IoContents {
    String(StringExpression),
    Format(FormatExpression),
    Bytes(LocalId),
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum MatchOwnershipMode {
    Borrowed,
    Consumed,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum MatchBindingMode {
    GuardView,
    BorrowedArm,
    ConsumedArm,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct MatchArmPlan {
    pub guard: Option<BlockId>,
    pub binding: BlockId,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum ControlFlowPlan {
    RetainedSources(RetainedSourcesPlan),
    CoreValue(CoreValueCallPlan),
    ElementDuplication(ElementDuplicationPlan),
    CollectionBuild(CollectionBuildPlan),
    Assertion(Box<AssertionPlan>),
    Given(GivenControlFlowPlan),
    When(WhenResultPlan),
    DoWhile(DoWhilePlan),
    Foreach(ForeachPlan),
    PublicForeach(Box<PublicForeachPlan>),
    Finalizer(FinalizerRegionPlan),
    ListAlgorithm(Box<ListAlgorithmPlan>),
}

/// Checked lifetime contract, including inputs that need a native borrow home.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Default, PartialEq, Eq)]
pub struct RetainedSourcesPlan {
    pub returns: Vec<RetainedSource>,
    pub constructs: Vec<RetainedSource>,
    pub independent_parameters: Vec<LocalId>,
    pub promotions: Vec<(PropertyId, LocalId)>,
    pub stores: Vec<RetainedStore>,
    pub exceptional_stores: Vec<RetainedStore>,
    pub removals: Vec<RetainedStorageSelection>,
    pub exceptional_removals: Vec<RetainedStorageSelection>,
    pub returned_selectors: Vec<RetainedStorageSelector>,
    pub returned_storage: Option<RetainedReturnedStorage>,
}

impl RetainedSourcesPlan {
    /// A region return signature promises its retained source to every caller,
    /// so the plan states that source even when this callable's body does not
    /// need it: an interface entry that selects an implementation returning an
    /// independent region, or a generic instance with such an implementation.
    pub(crate) fn state_region_contract(
        &mut self,
        return_type: ReturnType,
        contract: Option<ReturnBorrow>,
        source: impl Fn(BorrowSource) -> LocalId,
    ) {
        let ReturnType::Value(Type::Region(_) | Type::NullableRegion(_)) = return_type else {
            return;
        };
        let Some(borrow) = contract.filter(|borrow| borrow.kind == ReturnBorrowKind::Retained)
        else {
            return;
        };
        let local = source(borrow.source);
        if !self
            .returns
            .iter()
            .any(|source| source.local == local && source.satisfies(&borrow))
        {
            self.returns.push(RetainedSource {
                local,
                inherited: false,
                writable: borrow.writable,
                lifetime: borrow.lifetime,
                owned_path: Vec::new(),
            });
        }
    }

    /// The plan of an entry that passes its parameters to this plan's
    /// callable and returns that callable's result: an interface entry or a
    /// virtual return adapter. The entry returns, stores and removes exactly
    /// what the callable does and constructs nothing itself. `parameter` maps
    /// each of the callable's parameters to the entry's.
    pub(crate) fn forwarded(&self, parameter: impl Fn(LocalId) -> LocalId) -> Self {
        let source = |source: &RetainedSource| RetainedSource {
            local: parameter(source.local),
            ..source.clone()
        };
        let store = |store: &RetainedStore| RetainedStore {
            destination: parameter(store.destination),
            path: store.path.clone(),
            identity: store.identity.clone(),
            sources: store.sources.iter().map(source).collect(),
        };
        let selector = |selector: &RetainedStorageSelector| match selector {
            RetainedStorageSelector::Input(local) => {
                RetainedStorageSelector::Input(parameter(*local))
            }
            other => other.clone(),
        };
        let selection = |selection: &RetainedStorageSelection| {
            let mut selectors = selection.selectors.iter().map(selector).collect::<Vec<_>>();
            selectors.sort();
            RetainedStorageSelection {
                destination: parameter(selection.destination),
                path: selection.path.clone(),
                selectors,
            }
        };
        Self {
            returns: self.returns.iter().map(source).collect(),
            constructs: Vec::new(),
            independent_parameters: self
                .independent_parameters
                .iter()
                .map(|local| parameter(*local))
                .collect(),
            promotions: Vec::new(),
            stores: self.stores.iter().map(store).collect(),
            exceptional_stores: self.exceptional_stores.iter().map(store).collect(),
            removals: self.removals.iter().map(selection).collect(),
            exceptional_removals: self.exceptional_removals.iter().map(selection).collect(),
            returned_selectors: self.returned_selectors.iter().map(selector).collect(),
            returned_storage: self.returned_storage.as_ref().map(|storage| {
                RetainedReturnedStorage {
                    inputs: storage
                        .inputs
                        .iter()
                        .map(|local| parameter(*local))
                        .collect(),
                    direct: storage.direct.iter().map(source).collect(),
                    members: storage
                        .members
                        .iter()
                        .map(|member| RetainedReturnedMember {
                            sources: member.sources.iter().map(source).collect(),
                            ..member.clone()
                        })
                        .collect(),
                    selections: storage.selections.iter().map(selection).collect(),
                }
            }),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Default, PartialEq, Eq)]
pub struct RetainedReturnedStorage {
    pub inputs: Vec<LocalId>,
    pub direct: Vec<RetainedSource>,
    pub members: Vec<RetainedReturnedMember>,
    pub selections: Vec<RetainedStorageSelection>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq, Hash)]
pub struct RetainedStorageSelection {
    pub destination: LocalId,
    pub path: Vec<PropertyId>,
    pub selectors: Vec<RetainedStorageSelector>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct RetainedReturnedMember {
    pub identity: RetainedStorageIdentity,
    pub path: Vec<PropertyId>,
    pub sources: Vec<RetainedSource>,
    pub repeated: bool,
}

#[derive(
    Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq, Hash, PartialOrd, Ord,
)]
pub enum RetainedStorageSelector {
    Member(RetainedStorageIdentity),
    Input(LocalId),
    All,
    Unknown,
}

#[derive(
    Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq, Hash, PartialOrd, Ord,
)]
pub struct RetainedStorageIdentity {
    pub origin: Span,
    pub callers: Vec<Span>,
}

impl RetainedStorageIdentity {
    pub(crate) fn at_call(&self, site: Span) -> Self {
        let mut identity = self.clone();
        if !identity.callers.contains(&site) {
            identity.callers.push(site);
        }
        identity
    }
}

/// An input owner receives these loans on the corresponding call outcome.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct RetainedStore {
    pub destination: LocalId,
    pub path: Vec<PropertyId>,
    pub identity: RetainedStorageIdentity,
    pub sources: Vec<RetainedSource>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq, Hash)]
pub struct RetainedSource {
    pub local: LocalId,
    pub inherited: bool,
    pub writable: bool,
    pub lifetime: RetainedLifetime,
    pub owned_path: Vec<PropertyId>,
}

impl RetainedSource {
    /// Whether retaining this source keeps what `contract` promises: no more
    /// access than it grants, and a loan that ends as it says.
    pub(crate) fn satisfies(&self, contract: &ReturnBorrow) -> bool {
        (!self.writable || contract.writable) && contract.lifetime.accepts(self.lifetime)
    }
}

/// Selection evidence for an implicit core-contract call. Execution still uses
/// the ordinary direct/indirect call and checked-outcome instructions.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct CoreValueCallPlan {
    pub operation: crate::compiler_known_contracts::CoreValueOperation,
    pub receiver: LocalId,
    pub interface: InterfaceTypeId,
    pub slot: usize,
    pub target: CoreValueCallTarget,
    pub result: LocalId,
    pub call: BlockId,
    pub success: BlockId,
    pub source_span: Span,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum CoreValueCallTarget {
    Direct {
        function: FunctionId,
        vtable: InterfaceVtableId,
    },
    Erased,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ElementDuplicationPlan {
    pub source: LocalId,
    pub result: LocalId,
    pub entry: BlockId,
    pub call: BlockId,
    pub absent: Option<BlockId>,
    pub exit: BlockId,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct CollectionBuildPlan {
    pub kind: CollectionBuildKind,
    pub output: LocalId,
    pub source: LocalId,
    pub count: LocalId,
    pub index: LocalId,
    pub setup: BlockId,
    pub header: BlockId,
    pub body: BlockId,
    pub append: BlockId,
    pub exit: BlockId,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum CollectionBuildKind {
    Fill,
    PreservingFrom,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum ForeachIterationKind {
    ValueOnly,
    SequenceIndex,
    DictionaryKey,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum ForeachProjection {
    Main,
    Keys,
    Values,
}

/// Validation identity for a source foreach loop. Execution uses the ordinary
/// CFG and collection operands named here.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ForeachPlan {
    pub collection: LocalId,
    pub collection_type: CollectionTypeId,
    pub iteration_kind: ForeachIterationKind,
    pub projection: ForeachProjection,
    pub first_binding: Option<LocalId>,
    pub value_binding: LocalId,
    pub value_writable: bool,
    pub index: LocalId,
    pub setup: BlockId,
    pub header: BlockId,
    pub body: BlockId,
    pub update: BlockId,
    pub exit: BlockId,
    pub continue_sources: Vec<BlockId>,
    pub source_span: Span,
}

/// Checked protocol calls and loop regions share one cursor and source loan.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct PublicForeachPlan {
    pub source: LocalId,
    pub cursor: LocalId,
    pub value_binding: LocalId,
    pub calls: [IterationCallPlan; 4],
    pub header: BlockId,
    pub body: BlockId,
    pub update: BlockId,
    pub exit: BlockId,
    pub continue_sources: Vec<BlockId>,
    pub source_span: Span,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct IterationCallPlan {
    pub operation: crate::compiler_known_contracts::IterationOperation,
    pub receiver: LocalId,
    pub interface: InterfaceTypeId,
    pub slot: usize,
    pub target: CoreValueCallTarget,
    pub result: Option<LocalId>,
    pub call: BlockId,
    pub success: BlockId,
}

/// Validation identity for one compiler-known terminal expectation. Execution
/// uses the ordinary CFG and checked-Error path referenced here; no expectation
/// object or backend-specific assertion instruction exists at runtime.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct AssertionPlan {
    pub matcher: crate::assertions::AssertionMatcher,
    pub negated: bool,
    pub actual: Option<AssertionOperandPlan>,
    pub actual_type_name: Option<String>,
    pub expected: Option<AssertionOperandPlan>,
    pub expected_type_name: Option<String>,
    pub user_message: Option<LocalId>,
    pub error: LocalId,
    pub descriptor: ErrorDescriptorId,
    pub setup: BlockId,
    pub success: BlockId,
    pub failure: BlockId,
    pub source_span: Span,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum AssertionOperandPlan {
    Local { local: LocalId, ty: Type },
    Null,
}

#[derive(
    Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
pub enum ListAlgorithmKind {
    Map,
    Filter,
    Reduce,
}

/// Validation identity for one fully specialized List algorithm. Execution
/// uses the ordinary CFG and indirect-call terminators referenced here.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ListAlgorithmPlan {
    pub kind: ListAlgorithmKind,
    pub source: LocalId,
    pub source_collection: CollectionTypeId,
    pub element_type: Type,
    pub result_type: Type,
    pub accumulator_type: Option<Type>,
    pub callback: LocalId,
    pub callback_type: FunctionTypeId,
    pub callback_access: FunctionInvocationMode,
    pub required_checked_effects: Vec<CheckedEffect>,
    pub ambient_checked_effects: Vec<CheckedEffect>,
    pub test_assertion_checked_effects: Vec<CheckedEffect>,
    /// Complete runtime transport profile: required plus automatic effects.
    pub checked_effects: Vec<CheckedEffect>,
    pub output: Option<LocalId>,
    pub accumulator: Option<LocalId>,
    pub count: LocalId,
    pub index: LocalId,
    pub callback_result: Option<LocalId>,
    pub callback_failure: Option<BlockId>,
    pub filter_selected: Option<BlockId>,
    pub filter_append: Option<BlockId>,
    pub filter_duplicate: Option<LocalId>,
    pub setup: BlockId,
    pub header: BlockId,
    pub body: BlockId,
    pub callback_success: BlockId,
    pub update: BlockId,
    pub exit: BlockId,
    pub source_span: Span,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum FinalizerAttachment {
    If,
    When,
    While,
    DoWhile,
    Try,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum StructuredExitKind {
    Normal,
    WhenYield { result: LocalId },
    FunctionReturn { value: Option<LocalId> },
    Break,
    Continue,
    CheckedError { error: LocalId },
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct FinalizerExitPlan {
    pub kind: StructuredExitKind,
    pub source: BlockId,
    pub continuation: BlockId,
    /// Owned payload that must be destroyed if this pending exit is replaced
    /// by a checked Error raised by the finalizer.
    pub superseded_payload: Option<LocalId>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct FinalizerReplacementCasePlan {
    pub pending_exit: usize,
    pub entry: BlockId,
    pub dropped_payload: Option<LocalId>,
}

/// One checked failure path originating in a source finalizer. The replacement
/// Error is acquired before dispatching on the pending exit, then each case
/// destroys that exit's owned payload and forwards the replacement outward.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct FinalizerReplacementPlan {
    pub source: BlockId,
    pub replacement_error: LocalId,
    pub cases: Vec<FinalizerReplacementCasePlan>,
}

/// Validation identity for one source `finally`. Execution uses the ordinary
/// CFG described here; backends never receive a runtime finalizer object.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct FinalizerRegionPlan {
    pub id: FinalizerRegionId,
    pub parent: Option<FinalizerRegionId>,
    pub attachment: FinalizerAttachment,
    pub activation: BlockId,
    pub entry: BlockId,
    pub completion: BlockId,
    pub discriminator: LocalId,
    pub body_blocks: Vec<BlockId>,
    pub exits: Vec<FinalizerExitPlan>,
    pub replacements: Vec<FinalizerReplacementPlan>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum GivenAttachment {
    If,
    When,
    While,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct GivenControlFlowPlan {
    pub attachment: GivenAttachment,
    pub setup_entry: BlockId,
    pub setup_exit: BlockId,
    pub predicates: Vec<GivenPredicatePlan>,
    pub condition: BlockId,
    pub condition_type: Type,
    pub gate_failed: Option<BlockId>,
    pub continue_sources: Vec<BlockId>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct GivenPredicatePlan {
    pub block: BlockId,
    pub ty: Type,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum WhenResultOwnership {
    Borrowed,
    Owned,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct WhenResultPlan {
    pub result: LocalId,
    pub ownership: WhenResultOwnership,
    pub branches: Vec<BlockId>,
    pub merge: BlockId,
    pub error_exit: Option<ConditionalErrorExit>,
}

/// An enclosing checked-error destination, outside a conditional value region.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct ConditionalErrorExit {
    pub error: LocalId,
    pub destination: BlockId,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct DoWhilePlan {
    pub entry: BlockId,
    pub body: BlockId,
    pub condition: BlockId,
    pub condition_type: Type,
    pub exit: BlockId,
    pub continue_sources: Vec<BlockId>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum CollectionMutationOp {
    Initialize,
    Add,
    InsertAt,
    Remove,
    Push,
    PushFront,
    PushBack,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum IndirectCallee {
    Closure(FunctionExpression),
    /// The receiver is also argument zero of the private entry signature.
    InterfaceMethod {
        receiver: LocalId,
        interface: InterfaceTypeId,
        slot: usize,
    },
}

impl From<FunctionExpression> for IndirectCallee {
    fn from(value: FunctionExpression) -> Self {
        Self::Closure(value)
    }
}

impl fmt::Display for IndirectCallee {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closure(value) => value.fmt(formatter),
            Self::InterfaceMethod {
                receiver,
                interface,
                slot,
            } => write!(
                formatter,
                "interface#{} local{} slot{slot}",
                interface.0, receiver.0
            ),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum Terminator {
    Return(Rvalue),
    ReturnVoid,
    Panic {
        message: StringExpression,
        span: Span,
    },
    Unreachable,
    Jump(BlockId),
    Branch {
        condition: BoolExpression,
        then_block: BlockId,
        else_block: BlockId,
    },
    CheckedCall {
        function: FunctionId,
        args: Vec<Rvalue>,
        result: Option<LocalId>,
        error: LocalId,
        success: BlockId,
        failure: BlockId,
        span: Span,
    },
    IndirectCall {
        callee: IndirectCallee,
        function_type: FunctionTypeId,
        invocation_mode: FunctionInvocationMode,
        args: Vec<Rvalue>,
        result: Option<LocalId>,
        continuation: BlockId,
        span: Span,
    },
    CheckedIndirectCall {
        callee: IndirectCallee,
        function_type: FunctionTypeId,
        invocation_mode: FunctionInvocationMode,
        args: Vec<Rvalue>,
        result: Option<LocalId>,
        error: LocalId,
        success: BlockId,
        failure: BlockId,
        span: Span,
    },
    CheckedConstruct {
        class: ClassId,
        properties: Vec<PropertyValue>,
        constructor: FunctionId,
        args: Vec<Rvalue>,
        result: LocalId,
        error: LocalId,
        success: BlockId,
        failure: BlockId,
        span: Span,
    },
    CheckedIo {
        operation: CheckedIoOperation,
        result: Option<LocalId>,
        error: LocalId,
        success: BlockId,
        failure: BlockId,
        span: Span,
    },
    /// An observable, fallible Time operation, never a pure value expression.
    CheckedDeadlineFromNow {
        duration: LocalId,
        result: Option<LocalId>,
        error: LocalId,
        success: BlockId,
        failure: BlockId,
        span: Span,
    },
    /// Concurrency owns notification failure; success has no result value.
    CheckedCancellationRequest {
        source: LocalId,
        result: Option<LocalId>,
        error: LocalId,
        success: BlockId,
        failure: BlockId,
        span: Span,
    },
    ErrorSwitch {
        error: LocalId,
        /// An Error no case names continues at `fallback`.
        cases: Vec<(ErrorDescriptorId, BlockId)>,
        fallback: BlockId,
    },
    PropagateError {
        error: LocalId,
    },
}

impl Terminator {
    /// The blocks control can reach next, in a fixed order. A terminator
    /// that returns, propagates an Error, panics or is unreachable has none.
    /// Every target of the terminator, in `targets` order, to retarget.
    pub fn targets_mut(&mut self) -> Vec<&mut BlockId> {
        match self {
            Self::Jump(target) => vec![target],
            Self::Branch {
                then_block,
                else_block,
                ..
            } => vec![then_block, else_block],
            Self::CheckedCall {
                success, failure, ..
            }
            | Self::CheckedIndirectCall {
                success, failure, ..
            }
            | Self::CheckedConstruct {
                success, failure, ..
            }
            | Self::CheckedIo {
                success, failure, ..
            }
            | Self::CheckedDeadlineFromNow {
                success, failure, ..
            }
            | Self::CheckedCancellationRequest {
                success, failure, ..
            } => vec![success, failure],
            Self::IndirectCall { continuation, .. } => vec![continuation],
            Self::ErrorSwitch {
                cases, fallback, ..
            } => cases
                .iter_mut()
                .map(|(_, target)| target)
                .chain(std::iter::once(fallback))
                .collect(),
            Self::Return(_)
            | Self::ReturnVoid
            | Self::Panic { .. }
            | Self::Unreachable
            | Self::PropagateError { .. } => Vec::new(),
        }
    }

    pub fn targets(&self) -> Vec<BlockId> {
        match self {
            Self::Jump(target) => vec![*target],
            Self::Branch {
                then_block,
                else_block,
                ..
            } => vec![*then_block, *else_block],
            Self::CheckedCall {
                success, failure, ..
            }
            | Self::CheckedIndirectCall {
                success, failure, ..
            }
            | Self::CheckedConstruct {
                success, failure, ..
            }
            | Self::CheckedIo {
                success, failure, ..
            }
            | Self::CheckedDeadlineFromNow {
                success, failure, ..
            }
            | Self::CheckedCancellationRequest {
                success, failure, ..
            } => vec![*success, *failure],
            Self::IndirectCall { continuation, .. } => vec![*continuation],
            Self::ErrorSwitch {
                cases, fallback, ..
            } => cases
                .iter()
                .map(|(_, target)| *target)
                .chain(std::iter::once(*fallback))
                .collect(),
            Self::Return(_)
            | Self::ReturnVoid
            | Self::Panic { .. }
            | Self::Unreachable
            | Self::PropagateError { .. } => Vec::new(),
        }
    }
}

/// One unsafe context written outside every other one, in one lowered
/// function (Decision 0148 sections 22 and 23). Cranelift and LLVM compile
/// its blocks inline. For the interpreter and PHP output the native
/// companion library runs them as one function, and the host resumes at
/// `continuation` or at the exit the region took.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct UnsafeRegion {
    /// SHA-256 over package identity, source identity, span and type
    /// arguments, in lowercase hexadecimal. Every lowering of one
    /// specialization yields the same region and the same identity.
    pub id: String,
    pub form: crate::foreign::UnsafeContextForm,
    /// The `unsafe` keyword.
    pub keyword: Span,
    /// The block of `unsafe { }`, or the whole `unsafe(<expression>)`.
    pub span: Span,
    /// The region's first block, the only one code outside it reaches.
    pub entry: BlockId,
    /// Every block of the region in ascending order, `entry` first.
    pub blocks: Vec<BlockId>,
    /// Where control continues when the region falls through (status 0).
    pub continuation: BlockId,
    /// The local holding an expression region's value: written inside the
    /// region and read after it.
    pub result: Option<LocalId>,
    /// One slot per local the region reads or writes from its surroundings,
    /// in order of first use inside it.
    pub inputs: Vec<UnsafeRegionValue>,
    /// The inputs the region writes, moves or destroys: their final values
    /// cross back before the host resumes, on every exit. A local the region
    /// writes and the host uses after it (a result, an Error, a temporary
    /// the enclosing statement destroys) is one of them.
    pub outputs: Vec<UnsafeRegionValue>,
    /// Every edge that leaves the region other than fallthrough, in the
    /// order lowering produced them. A break or continue target index is
    /// the position of its exit here.
    pub exits: Vec<UnsafeRegionExit>,
}

impl UnsafeRegion {
    pub fn contains(&self, block: BlockId) -> bool {
        self.blocks
            .binary_search_by_key(&block.0, |block| block.0)
            .is_ok()
    }
}

/// The native companion library's plan (Decision 0148 sections 22 and 23,
/// entry ABI version 1), built by `companion::plan`.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Default, PartialEq, Eq)]
pub struct Companion {
    /// One entry per region identity, in identity order.
    pub regions: Vec<CompanionRegion>,
    /// Operation `n` is `host_operations[n - 1]`; operation 0
    /// (`ACCEPT_OUTPUT_OPERATION`) hands an output to the host.
    pub host_operations: Vec<HostOperation>,
    /// One callback per C-callable function, in `Program::c_entries` order;
    /// their operations follow every host operation.
    pub callbacks: Vec<CompanionCallback>,
    /// One binding entry per extern declaration's function a region
    /// reaches, in function order.
    pub bindings: Vec<CompanionBinding>,
}

/// The entry through which a host calls an extern declaration's function
/// (Decision 0148 section 23): a host operation's statement can call one,
/// and the foreign call it makes runs in the companion. The companion
/// exports it as
/// `int32 doria_binding_v1_<n>(DrRegionHostV1 *, const void *callerFrame,
/// void *arguments, void *results)`: it checks the thread, runs at the
/// caller's frame, loads the parameters from `arguments`, calls the
/// function and stores its return value in `results`, and returns 0.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct CompanionBinding {
    /// The binding's position, which its exported name carries.
    pub index: usize,
    pub function: FunctionId,
    pub arguments: SlotRecord,
    pub results: SlotRecord,
    /// The generated entry. Its id follows every callback's forwarder.
    pub entry: Function,
}

impl Companion {
    /// Whether the program has no native companion library: no unsafe
    /// regions and no C-callable functions. A C-callable function's name is
    /// the address of its callback's C entry, so a program with one has a
    /// companion even without regions.
    pub fn is_empty(&self) -> bool {
        self.regions.is_empty() && self.callbacks.is_empty()
    }
}

impl CompanionBinding {
    pub fn entry_symbol(&self) -> String {
        format!("doria_binding_v1_{}", self.index)
    }
}

/// A C-callable function (Decision 0148 section 23, Callbacks): the
/// companion holds its C entry, exported as `doria_callback_v1_<n>`, which
/// checks the thread and forwards the call to the host as operation
/// `operation`, whose arguments are the function's parameters and whose
/// results are its return value. The body runs on the host, which holds
/// the function's C function pointer value as that entry's address.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct CompanionCallback {
    pub operation: u32,
    pub function: FunctionId,
    pub arguments: SlotRecord,
    pub results: SlotRecord,
    /// The forwarding function the C entry calls. Its id follows every
    /// region entry, and region entries take its C entry address in place
    /// of the function's.
    pub forwarder: Function,
}

impl CompanionCallback {
    /// The exported C entry, numbered by the callback's operation.
    pub fn entry_symbol(&self) -> String {
        format!("doria_callback_v1_{}", self.operation)
    }
}

impl Companion {
    /// Whether `function` is a region entry, whose C entry links its frame
    /// to the host frame it receives.
    pub fn is_region_entry(&self, function: FunctionId) -> bool {
        self.regions
            .iter()
            .any(|region| region.entry.id == function)
    }

    /// Whether `function` is a binding entry, whose C entry runs at the
    /// host frame it receives.
    pub fn is_binding_entry(&self, function: FunctionId) -> bool {
        self.bindings
            .iter()
            .any(|binding| binding.entry.id == function)
    }
}

/// The reserved host operation through which the companion hands each
/// output whose content it owns (a string, a buffer or a foreign string)
/// to the host before its own cleanup. Its arguments and results are both
/// the output slot: the host reads the content, and writes the host token
/// it returns into the slot's first word, 0 when the slot holds no value.
pub const ACCEPT_OUTPUT_OPERATION: u32 = 0;

/// One region identity and its C-ABI entry
/// `int32 doria_region_v1_<id>(DrRegionHostV1 *, const void *, void *, void *)`.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct CompanionRegion {
    pub id: String,
    /// Every lowering of the region, ordinary and direct, in function
    /// order. The companion compiles the first; the others have the same
    /// inputs, outputs, result and exits.
    pub lowerings: Vec<RegionLowering>,
    /// The `inputs` record: the region's inputs other than host tokens.
    pub inputs: SlotRecord,
    /// The `outputs` record: the region's outputs other than host tokens
    /// and its result, then the result, then the `int32` index of the exit
    /// taken.
    pub outputs: SlotRecord,
    /// The entry itself, generated from the first lowering's region
    /// blocks. Its id follows every function of the program, and its
    /// parameters are the host, the caller's frame, `inputs` and `outputs`.
    pub entry: Function,
}

impl CompanionRegion {
    pub fn entry_symbol(&self) -> String {
        format!("doria_region_v1_{}", self.id)
    }
}

/// A C-layout record of companion slots (Decision 0148 section 23, entry
/// ABI version 1): a region's inputs or outputs, or a host operation's
/// arguments or results. The host allocates every record zero-filled; a
/// slot nobody writes holds no value.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Default, PartialEq, Eq)]
pub struct SlotRecord {
    pub slots: Vec<CompanionSlot>,
    /// The offset of the trailing `int32` index: the exit a region took, or
    /// the target a host operation at a terminator took.
    pub index: Option<u64>,
    pub size: u64,
    pub align: u64,
}

/// One value of a slot record, `offset` bytes into it.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct CompanionSlot {
    pub value: UnsafeRegionValue,
    pub offset: u64,
}

/// How a `Statement::RegionSlot` moves a value between a slot and its local.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum SlotAccess {
    /// Assigns the slot's value to the local, releasing the value it
    /// replaces. Content (a string, a buffer, a foreign string) is copied
    /// into a value the companion owns; a region views the slot's memory.
    /// A null data pointer assigns the zero value.
    Load,
    /// Writes the local's value into the slot. Content is lent: the slot
    /// points at the companion's own storage until the companion changes
    /// or releases it. A local holding no value writes a null data pointer.
    Store,
}

/// A region of one lowered function: `functions[function].unsafe_regions[region]`.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct RegionLowering {
    pub function: FunctionId,
    pub region: usize,
}

/// One statement or terminator of a region that runs on the host, inside
/// the host frame suspended at the region entry, through
/// `host->call(host, id, arguments, results)`.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct HostOperation {
    pub id: u32,
    /// The index of its region in `Companion::regions`; the site is in that
    /// region's first lowering.
    pub region: usize,
    pub block: BlockId,
    pub site: HostOperationSite,
    /// The values the operation touches, in order of first touch, with
    /// their current values. Host tokens stay in the host frame.
    pub arguments: SlotRecord,
    /// The arguments the operation writes or moves, crossing back after
    /// it; a moved one crosses back with no value. A terminator's results
    /// end with the `int32` index of the target the host took.
    pub results: SlotRecord,
    /// For a terminator, its targets in `Terminator::targets` order.
    pub successors: Vec<BlockId>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum HostOperationSite {
    Statement(usize),
    Terminator,
}

/// One local crossing an unsafe region's edge (Decision 0148 section 23).
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct UnsafeRegionValue {
    pub local: LocalId,
    pub kind: UnsafeRegionValueKind,
    /// A nullable Copy value crosses as its non-null form does, plus its
    /// presence: native values and regions in their native nullable layout
    /// (a nullable pointer is one word whose null is zero), a `?string` as
    /// nullable text. A nullable Move value is a host token and records no
    /// presence of its own.
    pub nullable: bool,
}

impl UnsafeRegionValue {
    pub fn of(local: LocalId, ty: Type, collections: &[CollectionType]) -> Self {
        let kind = UnsafeRegionValueKind::of(ty, collections);
        let nullable = kind != UnsafeRegionValueKind::HostToken
            && matches!(
                ty,
                Type::NullableScalar(_)
                    | Type::NullableString
                    | Type::NullableRegion(_)
                    | Type::NullableForeignAggregate(_)
            );
        Self {
            local,
            kind,
            nullable,
        }
    }
}

/// How a value crosses between the host and the companion library, by
/// section 23's marshalling table.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum UnsafeRegionValueKind {
    /// By value in its native layout: integers, floats, `bool`, enums,
    /// boundary types, pointers, C function pointers, handles, foreign
    /// aggregates and Copy inline values.
    Native,
    /// A `string`, as UTF-8 bytes.
    Text,
    /// `Bytes` or a `T[]` of C-layout elements (those a region over the
    /// array addresses): copied into a native buffer, and copied back at
    /// every exit when the region writes it.
    Buffer,
    /// A byte region, or a typed array region over C-layout elements: over
    /// host storage it crosses as a buffer does; over foreign memory, as
    /// address and length.
    Region,
    /// `CString` or `Utf16String`, re-materialized natively.
    ForeignString,
    /// Every other value stays on the host as an opaque token: class
    /// instances, interfaces, other collections and the regions over them,
    /// closures, `mixed`, shared references and nullable Move values.
    HostToken,
}

impl UnsafeRegionValueKind {
    /// The crossing of `ty`. A nullable Copy value has the kind of its
    /// non-null form; `UnsafeRegionValue::nullable` records its presence.
    pub fn of(ty: Type, collections: &[CollectionType]) -> Self {
        let definition = |id: CollectionTypeId| {
            collections
                .get(id.0)
                .filter(|collection| collection.id == id)
                .expect("a lowered collection type has its registry slot")
        };
        match ty {
            Type::Scalar(scalar) | Type::NullableScalar(scalar) => Self::of_scalar(scalar),
            Type::ForeignAggregate(_) | Type::NullableForeignAggregate(_) => Self::Native,
            Type::String | Type::NullableString => Self::Text,
            // A region over elements only Doria reads stays on the host, as
            // the array it views does.
            Type::Region(region) | Type::NullableRegion(region) => match region.array {
                Some(array)
                    if crate::native_abi::foreign_element_layout(definition(array).value)
                        .is_none() =>
                {
                    Self::HostToken
                }
                _ => Self::Region,
            },
            Type::Collection(id) => {
                let collection = definition(id);
                match collection.kind {
                    CollectionKind::Bytes => Self::Buffer,
                    CollectionKind::ForeignString(_) => Self::ForeignString,
                    // Its elements cross as `{data, length}`, so they keep
                    // the C layout a region over the array addresses
                    // (section 8).
                    CollectionKind::TypedArray
                        if crate::native_abi::pointee_layout(collection.value).is_some() =>
                    {
                        Self::Buffer
                    }
                    _ => Self::HostToken,
                }
            }
            _ => Self::HostToken,
        }
    }

    const fn of_scalar(scalar: ScalarType) -> Self {
        match scalar {
            ScalarType::Integer(_)
            | ScalarType::Float(_)
            | ScalarType::Bool
            | ScalarType::Enum(_) => Self::Native,
            ScalarType::Inline(inline) if !inline.requires_owned_cleanup() => Self::Native,
            ScalarType::Inline(_) => Self::HostToken,
        }
    }
}
/// One edge out of an unsafe region.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct UnsafeRegionExit {
    /// The region block whose terminator leaves.
    pub source: BlockId,
    pub kind: UnsafeRegionExitKind,
    /// The landing block outside the region where the host finishes the
    /// route: it destroys the values the region does not own, crosses
    /// finalizers and reaches the loop target, catch or return. `None` when
    /// the source block's own terminator returns from the function.
    pub target: Option<BlockId>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum UnsafeRegionExitKind {
    Return,
    Break,
    Continue,
    CheckedError { error: LocalId },
}

impl UnsafeRegionExitKind {
    /// The status a region entry returns for this exit; 0 is fallthrough.
    pub const fn status(self) -> i32 {
        match self {
            Self::Return => 1,
            Self::Break => 2,
            Self::Continue => 3,
            Self::CheckedError { .. } => 4,
        }
    }
}
pub(crate) fn class_temporary_capacity(function: &Function) -> usize {
    function
        .blocks
        .iter()
        .map(|block| {
            block
                .statements
                .iter()
                .map(statement_class_temporary_capacity)
                .sum::<usize>()
                + terminator_class_temporary_capacity(&block.terminator)
        })
        .sum()
}

fn statement_class_temporary_capacity(statement: &Statement) -> usize {
    match statement {
        Statement::SetDiagnosticSite { .. } => 0,
        Statement::CompletePendingRequest { .. } => 0,
        Statement::CoreCollection { .. } => 0,
        Statement::AssignLocal { value, .. }
        | Statement::AssignLocalGroup { value, .. }
        | Statement::AssignProperty { value, .. }
        | Statement::AssignStatic { value, .. } => rvalue_class_temporary_capacity(value),
        Statement::CollectionAdd { value, .. } => rvalue_class_temporary_capacity(value),
        Statement::CollectionSet { key, value, .. } => {
            rvalue_class_temporary_capacity(key) + rvalue_class_temporary_capacity(value)
        }
        Statement::AssignRegionIndex { index, value, .. }
        | Statement::AssignCollectionIndex { index, value, .. } => {
            rvalue_class_temporary_capacity(index) + rvalue_class_temporary_capacity(value)
        }
        Statement::CopyWithinByteRegion {
            offset,
            length,
            destination,
            ..
        } => {
            rvalue_class_temporary_capacity(offset)
                + rvalue_class_temporary_capacity(length)
                + rvalue_class_temporary_capacity(destination)
        }
        Statement::EndBorrow { .. }
        | Statement::AdvanceCollectionIterator { .. }
        | Statement::EchoStringLiteral(_)
        | Statement::BindClosureEnvironment { .. }
        | Statement::BindPayloadEnumFields { .. }
        | Statement::MatchResultPlan { .. }
        | Statement::ControlFlowPlan(_)
        | Statement::DropClass { .. }
        | Statement::CleanupConstructorPhase { .. }
        | Statement::DropSharedReference { .. }
        | Statement::DropWeakReference { .. }
        | Statement::DropWritableSharedReference { .. }
        | Statement::DropWritableWeakReference { .. }
        | Statement::DropSharedReferenceAccess { .. }
        | Statement::DropString { .. }
        | Statement::DropMixed { .. }
        | Statement::EnsureErrorOrigin { .. }
        | Statement::ExtractErrorObject { .. }
        | Statement::TakeProperty { .. }
        | Statement::DropError { .. }
        | Statement::DropPayloadEnum { .. }
        | Statement::DropInlineValue { .. }
        | Statement::CollectionClear { .. }
        | Statement::DropCollection { .. }
        | Statement::DropFunction { .. } => 0,
        Statement::ForeignCall { .. }
        | Statement::HostRecord { .. }
        | Statement::RegionSlot { .. }
        | Statement::CallHost { .. } => 0,
        Statement::ForeignField { access, .. } => match access {
            ForeignFieldAccess::Read { .. } | ForeignFieldAccess::Region { .. } => 0,
            ForeignFieldAccess::Write { value, .. } => rvalue_class_temporary_capacity(value),
        },
        Statement::Pointer { operation, .. } => match operation {
            PointerOperation::Write { value, .. } | PointerOperation::CreateHandle { value } => {
                rvalue_class_temporary_capacity(value)
            }
            PointerOperation::Offset { count, .. } => integer_class_temporary_capacity(count),
            PointerOperation::FromAddress { address } => integer_class_temporary_capacity(address),
            PointerOperation::ForeignRange { length, .. } => {
                integer_class_temporary_capacity(length)
            }
            PointerOperation::Read { .. }
            | PointerOperation::Address { .. }
            | PointerOperation::AddressOf { .. }
            | PointerOperation::RegionData { .. }
            | PointerOperation::ForeignStringData { .. }
            | PointerOperation::ReadForeignString { .. }
            | PointerOperation::CEntryAddress { .. }
            | PointerOperation::FromHandle { .. } => 0,
        },
        Statement::EchoString(value) | Statement::WriteStderr(value) => {
            string_class_temporary_capacity(value)
        }
        Statement::CallVoid { args, .. } | Statement::CallBorrowed { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        Statement::CallNullSafe { object, args, .. } => {
            nullable_class_temporary_capacity(object)
                + args
                    .iter()
                    .map(rvalue_class_temporary_capacity)
                    .sum::<usize>()
        }
        Statement::Printf(format) => format_class_temporary_capacity(format),
    }
}

fn terminator_class_temporary_capacity(terminator: &Terminator) -> usize {
    match terminator {
        Terminator::Return(value) => rvalue_class_temporary_capacity(value),
        Terminator::Panic { message, .. } => string_class_temporary_capacity(message),
        Terminator::Branch { condition, .. } => bool_class_temporary_capacity(condition),
        Terminator::CheckedCall { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        Terminator::IndirectCall { callee, args, .. }
        | Terminator::CheckedIndirectCall { callee, args, .. } => {
            (match callee {
                IndirectCallee::Closure(value) => function_class_temporary_capacity(value),
                IndirectCallee::InterfaceMethod { .. } => 0,
            }) + args
                .iter()
                .map(rvalue_class_temporary_capacity)
                .sum::<usize>()
        }
        Terminator::CheckedConstruct {
            properties, args, ..
        } => {
            properties
                .iter()
                .map(|property| match &property.source {
                    PropertyValueSource::Expression(value) => {
                        rvalue_class_temporary_capacity(value)
                    }
                    PropertyValueSource::ConstructorArgument(_)
                    | PropertyValueSource::ConstructorBody => 0,
                })
                .sum::<usize>()
                + args
                    .iter()
                    .map(rvalue_class_temporary_capacity)
                    .sum::<usize>()
        }
        Terminator::CheckedIo { operation, .. } => checked_io_class_temporary_capacity(operation),
        Terminator::CheckedDeadlineFromNow { .. }
        | Terminator::CheckedCancellationRequest { .. } => 0,
        Terminator::ErrorSwitch { .. } | Terminator::PropagateError { .. } => 0,
        Terminator::ReturnVoid | Terminator::Unreachable | Terminator::Jump(_) => 0,
    }
}

fn checked_io_class_temporary_capacity(operation: &CheckedIoOperation) -> usize {
    match operation {
        CheckedIoOperation::ObserveTransferGroup { .. } => 0,
        CheckedIoOperation::ConfigureTransferPlan { .. }
        | CheckedIoOperation::WatchTransferPlan { .. }
        | CheckedIoOperation::BeginTransferGroup { .. }
        | CheckedIoOperation::TransferGroupReadRegion { .. }
        | CheckedIoOperation::ResubmitTransfer { .. }
        | CheckedIoOperation::ResubmitWatch { .. }
        | CheckedIoOperation::TransferPlanKey { .. } => 0,
        CheckedIoOperation::NewReadinessSet { .. }
        | CheckedIoOperation::RegisterReadinessStream { .. }
        | CheckedIoOperation::UnregisterReadinessStream { .. }
        | CheckedIoOperation::BorrowReadinessStream { .. }
        | CheckedIoOperation::PendingRequestOutcome { .. } => 0,
        CheckedIoOperation::OpenOwnedFile { path, .. } => string_class_temporary_capacity(path),
        CheckedIoOperation::ReadOwnedFile { .. }
        | CheckedIoOperation::WriteOwnedFile { .. }
        | CheckedIoOperation::TransferStandardBytes { .. }
        | CheckedIoOperation::PreparePendingFile { .. }
        | CheckedIoOperation::PreparePendingStandard { .. }
        | CheckedIoOperation::CloseOwnedFile { .. }
        | CheckedIoOperation::ControlOwnedFile { .. }
        | CheckedIoOperation::Process { .. } => 0,
        CheckedIoOperation::ReadLine { prompt } => string_class_temporary_capacity(prompt),
        CheckedIoOperation::ReadFile { path, .. } => string_class_temporary_capacity(path),
        CheckedIoOperation::ReadStdinBytes => 0,
        CheckedIoOperation::WriteFile { path, contents, .. } => {
            string_class_temporary_capacity(path) + io_contents_class_temporary_capacity(contents)
        }
        CheckedIoOperation::WriteStream { contents, .. } => {
            io_contents_class_temporary_capacity(contents)
        }
    }
}

fn io_contents_class_temporary_capacity(contents: &IoContents) -> usize {
    match contents {
        IoContents::String(value) => string_class_temporary_capacity(value),
        IoContents::Format(value) => format_class_temporary_capacity(value),
        IoContents::Bytes(_) => 0,
    }
}

fn rvalue_class_temporary_capacity(value: &Rvalue) -> usize {
    usize::from(value.owned_temporary_shared().is_some())
        + usize::from(value.owned_temporary_payload_enum().is_some())
        + usize::from(
            value.mixed_ownership().has_shell() && value.transferred_owned_local().is_none(),
        )
        + match value {
            Rvalue::Value(value) => value_class_temporary_capacity(value),
            Rvalue::Region(value) => byte_region_class_temporary_capacity(value),
            Rvalue::NullableRegion(value) => nullable_byte_region_class_temporary_capacity(value),
            Rvalue::String(value) => string_class_temporary_capacity(value),
            Rvalue::Mixed(value) => mixed_class_temporary_capacity(value),
            Rvalue::NullableScalar(value) => nullable_scalar_class_temporary_capacity(value),
            Rvalue::NullableString(value) => nullable_string_class_temporary_capacity(value),
            Rvalue::NullableMixed(value) => nullable_mixed_class_temporary_capacity(value),
            Rvalue::Interface(InterfaceExpression { value, .. }) => match value {
                InterfaceValue::SharedPayload { .. }
                | InterfaceValue::NewCollectionIterator { .. } => 0,
                InterfaceValue::FromValue { value, .. } => rvalue_class_temporary_capacity(value),
                InterfaceValue::Upcast { source, .. } => {
                    rvalue_class_temporary_capacity(&Rvalue::Interface(*source.clone()))
                }
                InterfaceValue::FromClass { object, .. } => {
                    class_expression_temporary_capacity(object)
                }
                InterfaceValue::FromNullableClass { object, .. } => {
                    nullable_class_temporary_capacity(object)
                }
                InterfaceValue::Call { args, .. } => {
                    args.iter().map(rvalue_class_temporary_capacity).sum()
                }
                InterfaceValue::NarrowedLocal { .. }
                | InterfaceValue::Local { .. }
                | InterfaceValue::NullableLocalAssumeNonNull { .. }
                | InterfaceValue::Property { .. }
                | InterfaceValue::CollectionIndex { .. } => 0,
            },
            Rvalue::NullableInterface(NullableInterfaceExpression { value, .. }) => match value {
                NullableInterfaceValue::SharedPayload { .. } => 0,
                NullableInterfaceValue::Upcast { source, .. } => {
                    rvalue_class_temporary_capacity(&Rvalue::NullableInterface(*source.clone()))
                }
                NullableInterfaceValue::Present(value) => {
                    rvalue_class_temporary_capacity(&Rvalue::error(value.clone()))
                }
                NullableInterfaceValue::Call { args, .. } => {
                    args.iter().map(rvalue_class_temporary_capacity).sum()
                }
                NullableInterfaceValue::Null
                | NullableInterfaceValue::Local { .. }
                | NullableInterfaceValue::Property { .. }
                | NullableInterfaceValue::DictionaryGet { .. }
                | NullableInterfaceValue::CollectionIndex { .. } => 0,
            },
            Rvalue::Class(value) => class_expression_temporary_capacity(value),
            Rvalue::NullableClass(value) => nullable_class_temporary_capacity(value),
            Rvalue::SharedReference(value) => shared_class_temporary_capacity(value),
            Rvalue::WeakReference(value) => weak_class_temporary_capacity(value),
            Rvalue::NullableSharedReference(value) => {
                nullable_shared_class_temporary_capacity(value)
            }
            Rvalue::NullableWeakReference(value) => nullable_weak_class_temporary_capacity(value),
            Rvalue::WritableSharedReference(value) => match value {
                WritableSharedReferenceExpression::New { value, .. } => {
                    rvalue_class_temporary_capacity(value)
                }
                WritableSharedReferenceExpression::Call { args, .. } => {
                    args.iter().map(rvalue_class_temporary_capacity).sum()
                }
                WritableSharedReferenceExpression::Share { value, .. } => {
                    writable_shared_class_temporary_capacity(value)
                }
                WritableSharedReferenceExpression::Coalesce { left, right, .. } => {
                    nullable_writable_shared_class_temporary_capacity(left)
                        + writable_shared_class_temporary_capacity(right)
                }
                WritableSharedReferenceExpression::CollectionIndex { index, .. } => {
                    rvalue_class_temporary_capacity(index)
                }
                WritableSharedReferenceExpression::Local { .. }
                | WritableSharedReferenceExpression::NullableLocalAssumeNonNull { .. }
                | WritableSharedReferenceExpression::Property { .. } => 0,
            },
            Rvalue::WritableWeakReference(value) => match value {
                WritableWeakReferenceExpression::Call { args, .. } => {
                    args.iter().map(rvalue_class_temporary_capacity).sum()
                }
                WritableWeakReferenceExpression::Create { value, .. } => {
                    writable_shared_class_temporary_capacity(value)
                }
                WritableWeakReferenceExpression::Coalesce { left, right, .. } => {
                    nullable_writable_weak_class_temporary_capacity(left)
                        + writable_weak_class_temporary_capacity(right)
                }
                WritableWeakReferenceExpression::CollectionIndex { index, .. } => {
                    rvalue_class_temporary_capacity(index)
                }
                WritableWeakReferenceExpression::Local { .. }
                | WritableWeakReferenceExpression::NullableLocalAssumeNonNull { .. }
                | WritableWeakReferenceExpression::Property { .. } => 0,
            },
            Rvalue::NullableWritableSharedReference(value) => {
                nullable_writable_shared_class_temporary_capacity(value)
            }
            Rvalue::NullableWritableWeakReference(value) => {
                nullable_writable_weak_class_temporary_capacity(value)
            }
            Rvalue::SharedReferenceAccess(value) => match value {
                SharedReferenceAccessExpression::Call { args, .. } => {
                    args.iter().map(rvalue_class_temporary_capacity).sum()
                }
                SharedReferenceAccessExpression::Acquire { value, .. } => {
                    writable_shared_class_temporary_capacity(value)
                }
                SharedReferenceAccessExpression::CollectionIndex { index, .. } => {
                    rvalue_class_temporary_capacity(index)
                }
                SharedReferenceAccessExpression::Local { .. }
                | SharedReferenceAccessExpression::NullableLocalAssumeNonNull { .. }
                | SharedReferenceAccessExpression::Property { .. } => 0,
            },
            Rvalue::NullableSharedReferenceAccess(value) => {
                nullable_shared_access_class_temporary_capacity(value)
            }
            Rvalue::Collection(value) => collection_class_temporary_capacity(value),
            Rvalue::NullableCollection(value) => {
                nullable_collection_class_temporary_capacity(value)
            }
            Rvalue::PayloadEnum(value) => payload_enum_class_temporary_capacity(value),
            Rvalue::NullablePayloadEnum(value) => {
                nullable_payload_enum_class_temporary_capacity(value)
            }
            Rvalue::Function(value) => function_class_temporary_capacity(value),
            Rvalue::NullableFunction(value) => nullable_function_class_temporary_capacity(value),
            Rvalue::ForeignAggregate(value) => foreign_aggregate_class_temporary_capacity(value),
            Rvalue::NullableForeignAggregate(value) => {
                nullable_foreign_aggregate_class_temporary_capacity(value)
            }
        }
}

fn foreign_aggregate_class_temporary_capacity(value: &ForeignAggregateExpression) -> usize {
    match value {
        ForeignAggregateExpression::Construct { fields, .. } => fields
            .iter()
            .map(|field| rvalue_class_temporary_capacity(&field.value))
            .sum(),
        ForeignAggregateExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        ForeignAggregateExpression::CollectionIndex { index, .. } => {
            rvalue_class_temporary_capacity(index)
        }
        ForeignAggregateExpression::Local { .. }
        | ForeignAggregateExpression::Property { .. }
        | ForeignAggregateExpression::Static { .. }
        | ForeignAggregateExpression::NullableLocalAssumeNonNull { .. }
        | ForeignAggregateExpression::MixedPayload { .. } => 0,
    }
}

fn nullable_foreign_aggregate_class_temporary_capacity(
    value: &NullableForeignAggregateExpression,
) -> usize {
    match value {
        NullableForeignAggregateExpression::Present(value) => {
            foreign_aggregate_class_temporary_capacity(value)
        }
        NullableForeignAggregateExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableForeignAggregateExpression::CollectionIndex { index: key, .. }
        | NullableForeignAggregateExpression::CollectionGet { key, .. } => {
            rvalue_class_temporary_capacity(key)
        }
        NullableForeignAggregateExpression::Null(_)
        | NullableForeignAggregateExpression::Local { .. }
        | NullableForeignAggregateExpression::Property { .. }
        | NullableForeignAggregateExpression::Static { .. } => 0,
    }
}

fn byte_region_class_temporary_capacity(value: &RegionExpression) -> usize {
    match value {
        RegionExpression::CollectionIndex { index, .. } => rvalue_class_temporary_capacity(index),
        RegionExpression::Region {
            source,
            offset,
            length,
            ..
        } => {
            rvalue_class_temporary_capacity(source)
                + rvalue_class_temporary_capacity(offset)
                + rvalue_class_temporary_capacity(length)
        }
        RegionExpression::Local { .. } => 0,
        RegionExpression::Foreign { owner, .. } => rvalue_class_temporary_capacity(owner),
        RegionExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        RegionExpression::AssumePresent { value, .. } => {
            nullable_byte_region_class_temporary_capacity(value)
        }
        RegionExpression::Coalesce { left, right, .. } => {
            nullable_byte_region_class_temporary_capacity(left)
                + byte_region_class_temporary_capacity(right)
        }
    }
}

fn nullable_byte_region_class_temporary_capacity(value: &NullableRegionExpression) -> usize {
    match value {
        NullableRegionExpression::CollectionIndex { index: key, .. }
        | NullableRegionExpression::CollectionGet { key, .. } => {
            rvalue_class_temporary_capacity(key)
        }
        NullableRegionExpression::Null { .. } | NullableRegionExpression::Local { .. } => 0,
        NullableRegionExpression::Present(value) => byte_region_class_temporary_capacity(value),
        NullableRegionExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
    }
}

fn function_class_temporary_capacity(value: &FunctionExpression) -> usize {
    match value {
        FunctionExpression::Create { captures, .. } => captures
            .iter()
            .map(|capture| match capture {
                ClosureCaptureOperand::BorrowLocal { .. } => 0,
                ClosureCaptureOperand::CopyValue(value)
                | ClosureCaptureOperand::MoveValue(value) => rvalue_class_temporary_capacity(value),
            })
            .sum(),
        FunctionExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        FunctionExpression::CollectionIndex { index, .. } => rvalue_class_temporary_capacity(index),
        FunctionExpression::AssumePresent { value, .. } => {
            nullable_function_class_temporary_capacity(value)
        }
        FunctionExpression::Local { .. }
        | FunctionExpression::Property { .. }
        | FunctionExpression::MixedPayload { .. } => 0,
    }
}

fn nullable_function_class_temporary_capacity(value: &NullableFunctionExpression) -> usize {
    match value {
        NullableFunctionExpression::Present(value) => function_class_temporary_capacity(value),
        NullableFunctionExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableFunctionExpression::DictionaryGet { key, .. }
        | NullableFunctionExpression::CollectionIndex { index: key, .. } => {
            rvalue_class_temporary_capacity(key)
        }
        NullableFunctionExpression::Null { .. }
        | NullableFunctionExpression::Local { .. }
        | NullableFunctionExpression::Property { .. } => 0,
    }
}

fn payload_enum_class_temporary_capacity(value: &PayloadEnumExpression) -> usize {
    match value {
        PayloadEnumExpression::Construct { fields, .. }
        | PayloadEnumExpression::Call { args: fields, .. } => {
            fields.iter().map(rvalue_class_temporary_capacity).sum()
        }
        PayloadEnumExpression::Use { place, .. } => payload_enum_place_class_capacity(place),
        PayloadEnumExpression::Coalesce { left, right, .. } => {
            nullable_payload_enum_class_temporary_capacity(left)
                + payload_enum_class_temporary_capacity(right)
        }
    }
}

fn nullable_payload_enum_class_temporary_capacity(value: &NullablePayloadEnumExpression) -> usize {
    match value {
        NullablePayloadEnumExpression::Null(_) => 0,
        NullablePayloadEnumExpression::Value(value) => payload_enum_class_temporary_capacity(value),
        NullablePayloadEnumExpression::Use { place, .. } => {
            payload_enum_place_class_capacity(place)
        }
        NullablePayloadEnumExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullablePayloadEnumExpression::CollectionGet { key, .. } => {
            rvalue_class_temporary_capacity(key)
        }
        NullablePayloadEnumExpression::Coalesce { left, right, .. } => {
            nullable_payload_enum_class_temporary_capacity(left)
                + nullable_payload_enum_class_temporary_capacity(right)
        }
    }
}

fn payload_enum_place_class_capacity(place: &PayloadEnumPlace) -> usize {
    match place {
        PayloadEnumPlace::CollectionIndex { index, .. } => rvalue_class_temporary_capacity(index),
        PayloadEnumPlace::Local(_)
        | PayloadEnumPlace::NullableLocalAssumeNonNull(_)
        | PayloadEnumPlace::Static(_)
        | PayloadEnumPlace::Property { .. }
        | PayloadEnumPlace::MixedPayload { .. } => 0,
    }
}

fn nullable_collection_class_temporary_capacity(value: &NullableCollectionExpression) -> usize {
    match value {
        NullableCollectionExpression::Collection(value) => {
            collection_class_temporary_capacity(value)
        }
        NullableCollectionExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableCollectionExpression::Index { index, .. }
        | NullableCollectionExpression::CollectionGet { key: index, .. } => {
            rvalue_class_temporary_capacity(index)
        }
        NullableCollectionExpression::Coalesce { left, right, .. } => {
            nullable_collection_class_temporary_capacity(left)
                + nullable_collection_class_temporary_capacity(right)
        }
        NullableCollectionExpression::TryForeignString { text, .. } => {
            string_class_temporary_capacity(text)
        }
        NullableCollectionExpression::Null(_)
        | NullableCollectionExpression::Local { .. }
        | NullableCollectionExpression::Property { .. } => 0,
    }
}

fn nullable_shared_access_class_temporary_capacity(
    value: &NullableSharedReferenceAccessExpression,
) -> usize {
    match value {
        NullableSharedReferenceAccessExpression::Access(value) => match value.as_ref() {
            SharedReferenceAccessExpression::Call { args, .. } => {
                args.iter().map(rvalue_class_temporary_capacity).sum()
            }
            SharedReferenceAccessExpression::Acquire { value, .. } => {
                writable_shared_class_temporary_capacity(value)
            }
            SharedReferenceAccessExpression::CollectionIndex { index, .. } => {
                rvalue_class_temporary_capacity(index)
            }
            SharedReferenceAccessExpression::Local { .. }
            | SharedReferenceAccessExpression::NullableLocalAssumeNonNull { .. }
            | SharedReferenceAccessExpression::Property { .. } => 0,
        },
        NullableSharedReferenceAccessExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableSharedReferenceAccessExpression::NullSafeAcquire { value, .. } => {
            nullable_writable_shared_class_temporary_capacity(value)
        }
        NullableSharedReferenceAccessExpression::CollectionIndex { index, .. } => {
            rvalue_class_temporary_capacity(index)
        }
        NullableSharedReferenceAccessExpression::CollectionGet { key, .. } => {
            rvalue_class_temporary_capacity(key)
        }
        NullableSharedReferenceAccessExpression::Null { .. }
        | NullableSharedReferenceAccessExpression::Local { .. }
        | NullableSharedReferenceAccessExpression::Property { .. } => 0,
    }
}

fn writable_shared_class_temporary_capacity(value: &WritableSharedReferenceExpression) -> usize {
    match value {
        WritableSharedReferenceExpression::New { value, .. } => {
            rvalue_class_temporary_capacity(value)
        }
        WritableSharedReferenceExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        WritableSharedReferenceExpression::Share { value, .. } => {
            writable_shared_class_temporary_capacity(value)
        }
        WritableSharedReferenceExpression::Coalesce { left, right, .. } => {
            nullable_writable_shared_class_temporary_capacity(left)
                .max(writable_shared_class_temporary_capacity(right))
        }
        WritableSharedReferenceExpression::CollectionIndex { index, .. } => {
            rvalue_class_temporary_capacity(index)
        }
        WritableSharedReferenceExpression::Local { .. }
        | WritableSharedReferenceExpression::NullableLocalAssumeNonNull { .. }
        | WritableSharedReferenceExpression::Property { .. } => 0,
    }
}

fn writable_weak_class_temporary_capacity(value: &WritableWeakReferenceExpression) -> usize {
    match value {
        WritableWeakReferenceExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        WritableWeakReferenceExpression::Create { value, .. } => {
            writable_shared_class_temporary_capacity(value)
        }
        WritableWeakReferenceExpression::Coalesce { left, right, .. } => {
            nullable_writable_weak_class_temporary_capacity(left)
                .max(writable_weak_class_temporary_capacity(right))
        }
        WritableWeakReferenceExpression::CollectionIndex { index, .. } => {
            rvalue_class_temporary_capacity(index)
        }
        WritableWeakReferenceExpression::Local { .. }
        | WritableWeakReferenceExpression::NullableLocalAssumeNonNull { .. }
        | WritableWeakReferenceExpression::Property { .. } => 0,
    }
}

fn nullable_writable_shared_class_temporary_capacity(
    value: &NullableWritableSharedReferenceExpression,
) -> usize {
    match value {
        NullableWritableSharedReferenceExpression::Strong(value) => {
            writable_shared_class_temporary_capacity(value)
        }
        NullableWritableSharedReferenceExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableWritableSharedReferenceExpression::Acquire { value, .. } => {
            writable_weak_class_temporary_capacity(value)
        }
        NullableWritableSharedReferenceExpression::NullSafeShare { value, .. }
        | NullableWritableSharedReferenceExpression::Coalesce { left: value, .. } => {
            nullable_writable_shared_class_temporary_capacity(value)
        }
        NullableWritableSharedReferenceExpression::NullSafeAcquire { value, .. } => {
            nullable_writable_weak_class_temporary_capacity(value)
        }
        NullableWritableSharedReferenceExpression::DictionaryGet { key, .. } => {
            rvalue_class_temporary_capacity(key)
        }
        NullableWritableSharedReferenceExpression::Null(_)
        | NullableWritableSharedReferenceExpression::Local { .. }
        | NullableWritableSharedReferenceExpression::Property { .. } => 0,
    }
}

fn nullable_writable_weak_class_temporary_capacity(
    value: &NullableWritableWeakReferenceExpression,
) -> usize {
    match value {
        NullableWritableWeakReferenceExpression::Weak(value) => {
            writable_weak_class_temporary_capacity(value)
        }
        NullableWritableWeakReferenceExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableWritableWeakReferenceExpression::NullSafeCreate { value, .. } => {
            nullable_writable_shared_class_temporary_capacity(value)
        }
        NullableWritableWeakReferenceExpression::Coalesce { left, right, .. } => {
            nullable_writable_weak_class_temporary_capacity(left)
                .max(nullable_writable_weak_class_temporary_capacity(right))
        }
        NullableWritableWeakReferenceExpression::DictionaryGet { key, .. } => {
            rvalue_class_temporary_capacity(key)
        }
        NullableWritableWeakReferenceExpression::Null(_)
        | NullableWritableWeakReferenceExpression::Local { .. }
        | NullableWritableWeakReferenceExpression::Property { .. } => 0,
    }
}

fn shared_class_temporary_capacity(value: &SharedReferenceExpression) -> usize {
    match value {
        SharedReferenceExpression::New { value, .. } => rvalue_class_temporary_capacity(value),
        SharedReferenceExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        SharedReferenceExpression::Share { value, .. } => shared_class_temporary_capacity(value),
        SharedReferenceExpression::Coalesce { left, right, .. } => {
            nullable_shared_class_temporary_capacity(left)
                .max(shared_class_temporary_capacity(right))
        }
        SharedReferenceExpression::CollectionIndex { index, .. } => {
            rvalue_class_temporary_capacity(index)
        }
        SharedReferenceExpression::Local { .. }
        | SharedReferenceExpression::NullableLocalAssumeNonNull { .. }
        | SharedReferenceExpression::Property { .. } => 0,
    }
}

fn weak_class_temporary_capacity(value: &WeakReferenceExpression) -> usize {
    match value {
        WeakReferenceExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        WeakReferenceExpression::Create { value, .. } => shared_class_temporary_capacity(value),
        WeakReferenceExpression::Coalesce { left, right, .. } => {
            nullable_weak_class_temporary_capacity(left).max(weak_class_temporary_capacity(right))
        }
        WeakReferenceExpression::CollectionIndex { index, .. } => {
            rvalue_class_temporary_capacity(index)
        }
        WeakReferenceExpression::Local { .. }
        | WeakReferenceExpression::NullableLocalAssumeNonNull { .. }
        | WeakReferenceExpression::Property { .. } => 0,
    }
}

fn nullable_shared_class_temporary_capacity(value: &NullableSharedReferenceExpression) -> usize {
    match value {
        NullableSharedReferenceExpression::Shared(value) => shared_class_temporary_capacity(value),
        NullableSharedReferenceExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableSharedReferenceExpression::Acquire { value, .. } => {
            weak_class_temporary_capacity(value)
        }
        NullableSharedReferenceExpression::NullSafeShare { value, .. } => {
            nullable_shared_class_temporary_capacity(value)
        }
        NullableSharedReferenceExpression::NullSafeAcquire { value, .. } => {
            nullable_weak_class_temporary_capacity(value)
        }
        NullableSharedReferenceExpression::Coalesce { left, right, .. } => {
            nullable_shared_class_temporary_capacity(left)
                .max(nullable_shared_class_temporary_capacity(right))
        }
        NullableSharedReferenceExpression::DictionaryGet { key, .. } => {
            rvalue_class_temporary_capacity(key)
        }
        NullableSharedReferenceExpression::CollectionIndex { index, .. } => {
            rvalue_class_temporary_capacity(index)
        }
        NullableSharedReferenceExpression::Null(_)
        | NullableSharedReferenceExpression::Local { .. }
        | NullableSharedReferenceExpression::Property { .. } => 0,
    }
}

fn nullable_weak_class_temporary_capacity(value: &NullableWeakReferenceExpression) -> usize {
    match value {
        NullableWeakReferenceExpression::Weak(value) => weak_class_temporary_capacity(value),
        NullableWeakReferenceExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableWeakReferenceExpression::NullSafeCreate { value, .. } => {
            nullable_shared_class_temporary_capacity(value)
        }
        NullableWeakReferenceExpression::Coalesce { left, right, .. } => {
            nullable_weak_class_temporary_capacity(left)
                .max(nullable_weak_class_temporary_capacity(right))
        }
        NullableWeakReferenceExpression::DictionaryGet { key, .. } => {
            rvalue_class_temporary_capacity(key)
        }
        NullableWeakReferenceExpression::CollectionIndex { index, .. } => {
            rvalue_class_temporary_capacity(index)
        }
        NullableWeakReferenceExpression::Null(_)
        | NullableWeakReferenceExpression::Local { .. }
        | NullableWeakReferenceExpression::Property { .. } => 0,
    }
}

fn mixed_class_temporary_capacity(value: &MixedExpression) -> usize {
    match value {
        MixedExpression::BoxValue { value, .. } => value_class_temporary_capacity(value),
        MixedExpression::BoxForeignAggregate(value) => {
            foreign_aggregate_class_temporary_capacity(value)
        }
        MixedExpression::BoxString { value, .. } => string_class_temporary_capacity(value),
        MixedExpression::BoxClass { value, .. } => class_expression_temporary_capacity(value),
        MixedExpression::BoxInterface { value, .. } => {
            rvalue_class_temporary_capacity(&Rvalue::Interface((**value).clone()))
        }
        MixedExpression::BoxPayloadEnum { value } => payload_enum_class_temporary_capacity(value),
        MixedExpression::BoxFunction { value, .. } => function_class_temporary_capacity(value),
        MixedExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        MixedExpression::CollectionIndex { index, .. } => rvalue_class_temporary_capacity(index),
        MixedExpression::Local { transfer, .. } => usize::from(*transfer),
        MixedExpression::Null | MixedExpression::Property { .. } => 0,
    }
}

fn nullable_mixed_class_temporary_capacity(value: &NullableMixedExpression) -> usize {
    match value {
        NullableMixedExpression::Mixed(value) => mixed_class_temporary_capacity(value),
        NullableMixedExpression::BoxNullablePayloadEnum(value) => {
            nullable_payload_enum_class_temporary_capacity(value)
        }
        NullableMixedExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableMixedExpression::CollectionIndex { index, .. }
        | NullableMixedExpression::CollectionGet { key: index, .. } => {
            rvalue_class_temporary_capacity(index)
        }
        NullableMixedExpression::Coalesce { left, right, .. } => {
            nullable_mixed_class_temporary_capacity(left)
                + nullable_mixed_class_temporary_capacity(right)
        }
        NullableMixedExpression::Local { transfer, .. } => usize::from(*transfer),
        NullableMixedExpression::Null | NullableMixedExpression::Property { .. } => 0,
    }
}

fn collection_class_temporary_capacity(value: &CollectionExpression) -> usize {
    usize::from(value.owned_temporary_collection().is_some())
        + match value {
            CollectionExpression::Local { .. }
            | CollectionExpression::InterfaceReceiver { .. }
            | CollectionExpression::IteratorSource { .. } => 0,
            CollectionExpression::From { .. }
            | CollectionExpression::FinishConstruction { .. }
            | CollectionExpression::FromBytes { .. }
            | CollectionExpression::BytesFromArray { .. }
            | CollectionExpression::ReadStdinBytes { .. } => 0,
            CollectionExpression::Call { args, .. } => {
                args.iter().map(rvalue_class_temporary_capacity).sum()
            }
            CollectionExpression::StringIntrinsic(call) => {
                call.args.iter().map(rvalue_class_temporary_capacity).sum()
            }
            CollectionExpression::Literal { entries, .. } => entries
                .iter()
                .map(|entry| {
                    entry
                        .key
                        .as_ref()
                        .map_or(0, rvalue_class_temporary_capacity)
                        + rvalue_class_temporary_capacity(&entry.value)
                })
                .sum(),
            CollectionExpression::Fill { value, count, .. } => {
                rvalue_class_temporary_capacity(value) + integer_class_temporary_capacity(count)
            }
            CollectionExpression::ConstructionCapacity { count, .. }
            | CollectionExpression::BytesAllocate { length: count, .. } => {
                integer_class_temporary_capacity(count)
            }
            CollectionExpression::Index { index, .. } => rvalue_class_temporary_capacity(index),
            CollectionExpression::Property { .. }
            | CollectionExpression::SharedAccessPayload { .. } => 0,
            CollectionExpression::ReadFileBytes { path, .. }
            | CollectionExpression::ForeignString { text: path, .. } => {
                string_class_temporary_capacity(path)
            }
        }
}

fn value_class_temporary_capacity(value: &ValueExpression) -> usize {
    match value {
        ValueExpression::Integer(value) => integer_class_temporary_capacity(value),
        ValueExpression::Float(value) => float_class_temporary_capacity(value),
        ValueExpression::Bool(value) => bool_class_temporary_capacity(value),
        ValueExpression::Enum(value) => enum_class_temporary_capacity(value),
        ValueExpression::Inline(value) => inline_class_temporary_capacity(value),
    }
}

fn inline_class_temporary_capacity(value: &InlineValueExpression) -> usize {
    match value {
        InlineValueExpression::FromWord { word, .. } => integer_class_temporary_capacity(word),
        InlineValueExpression::CancellationToken { .. }
        | InlineValueExpression::InterfaceReceiver { .. }
        | InlineValueExpression::Use { .. } => 0,
        InlineValueExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        InlineValueExpression::Coalesce { left, right, .. } => {
            nullable_scalar_class_temporary_capacity(left) + inline_class_temporary_capacity(right)
        }
    }
}

fn enum_class_temporary_capacity(value: &EnumExpression) -> usize {
    match value {
        EnumExpression::Use { .. } | EnumExpression::Case(_) => 0,
        EnumExpression::Call { args, .. } => args.iter().map(rvalue_class_temporary_capacity).sum(),
        EnumExpression::Coalesce { left, right, .. } => {
            nullable_scalar_class_temporary_capacity(left) + enum_class_temporary_capacity(right)
        }
    }
}

fn integer_class_temporary_capacity(value: &IntegerExpression) -> usize {
    match value {
        IntegerExpression::InlineWord(value) => inline_class_temporary_capacity(value),
        IntegerExpression::Use { .. } | IntegerExpression::LastSystemCode => 0,
        IntegerExpression::Unary { operand, .. }
        | IntegerExpression::Convert { value: operand, .. } => {
            integer_class_temporary_capacity(operand)
        }
        IntegerExpression::Binary { left, right, .. } => {
            integer_class_temporary_capacity(left) + integer_class_temporary_capacity(right)
        }
        IntegerExpression::FloatToInt { value, .. } => float_class_temporary_capacity(value),
        IntegerExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        IntegerExpression::Coalesce { left, right, .. } => {
            nullable_scalar_class_temporary_capacity(left) + integer_class_temporary_capacity(right)
        }
        IntegerExpression::EnumBacking { value, .. } => enum_class_temporary_capacity(value),
        IntegerExpression::CopyRegion {
            destination,
            source,
            ..
        } => rvalue_class_temporary_capacity(destination) + rvalue_class_temporary_capacity(source),
        IntegerExpression::Terminal { .. } => 0,
    }
}

fn float_class_temporary_capacity(value: &FloatExpression) -> usize {
    match value {
        FloatExpression::Use { .. } => 0,
        FloatExpression::Negate { operand, .. } => float_class_temporary_capacity(operand),
        FloatExpression::Binary { left, right, .. } => {
            float_class_temporary_capacity(left) + float_class_temporary_capacity(right)
        }
        FloatExpression::IntToFloat { value } => integer_class_temporary_capacity(value),
        FloatExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        FloatExpression::Coalesce { left, right, .. } => {
            nullable_scalar_class_temporary_capacity(left) + float_class_temporary_capacity(right)
        }
    }
}

fn string_class_temporary_capacity(value: &StringExpression) -> usize {
    match value {
        StringExpression::Concat(parts) => parts.iter().map(string_class_temporary_capacity).sum(),
        StringExpression::Display(value) => value_class_temporary_capacity(value),
        StringExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        StringExpression::Format(format) => format_class_temporary_capacity(format),
        StringExpression::Coalesce { left, right } => {
            nullable_string_class_temporary_capacity(left) + string_class_temporary_capacity(right)
        }
        StringExpression::CollectionIndex { index, .. } => rvalue_class_temporary_capacity(index),
        StringExpression::CollectionKeyAt { offset, .. } => rvalue_class_temporary_capacity(offset),
        StringExpression::Intrinsic(call) => {
            call.args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        StringExpression::EnumBacking { value, .. } => enum_class_temporary_capacity(value),
        StringExpression::ErrorMessage(value) => {
            rvalue_class_temporary_capacity(&Rvalue::error((**value).clone()))
        }
        StringExpression::Literal(_)
        | StringExpression::Constant { .. }
        | StringExpression::Local(_)
        | StringExpression::NullableLocalAssumeNonNull(_)
        | StringExpression::MixedPayload(_)
        | StringExpression::Static(_)
        | StringExpression::Property { .. } => 0,
    }
}

fn nullable_string_class_temporary_capacity(value: &NullableStringExpression) -> usize {
    match value {
        NullableStringExpression::String(value) => string_class_temporary_capacity(value),
        NullableStringExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableStringExpression::EnumBacking { value, .. } => {
            nullable_scalar_class_temporary_capacity(value)
        }
        NullableStringExpression::Intrinsic(call) => {
            call.args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableStringExpression::NullSafeProperty { object, .. } => {
            nullable_class_temporary_capacity(object)
        }
        NullableStringExpression::NullSafeCall { object, args, .. } => {
            nullable_class_temporary_capacity(object)
                + args
                    .iter()
                    .map(rvalue_class_temporary_capacity)
                    .sum::<usize>()
        }
        NullableStringExpression::Coalesce { left, right } => {
            nullable_string_class_temporary_capacity(left)
                + nullable_string_class_temporary_capacity(right)
        }
        NullableStringExpression::DictionaryGet { key, .. } => rvalue_class_temporary_capacity(key),
        NullableStringExpression::ReadLine { prompt, .. } => {
            string_class_temporary_capacity(prompt)
        }
        NullableStringExpression::Null
        | NullableStringExpression::Local(_)
        | NullableStringExpression::Static(_)
        | NullableStringExpression::Property { .. } => 0,
    }
}

fn class_expression_temporary_capacity(value: &ClassExpression) -> usize {
    match value {
        ClassExpression::Upcast { value, .. } => class_expression_temporary_capacity(value),
        ClassExpression::FileReadinessSource { .. }
        | ClassExpression::StandardReadinessSource { .. }
        | ClassExpression::InterfacePayload { .. }
        | ClassExpression::InterfaceReceiver { .. }
        | ClassExpression::Local { .. }
        | ClassExpression::Property { .. }
        | ClassExpression::NullableLocalAssumeNonNull { .. }
        | ClassExpression::MixedPayload { .. }
        | ClassExpression::SharedAccessPayload { .. } => 0,
        ClassExpression::SharedPayload { reference, .. } => {
            usize::from(reference.owned_temporary().is_some())
                + shared_class_temporary_capacity(reference)
        }
        ClassExpression::Call { args, .. } => {
            usize::from(value.owned_temporary_class().is_some())
                + args
                    .iter()
                    .map(rvalue_class_temporary_capacity)
                    .sum::<usize>()
        }
        ClassExpression::New {
            properties, args, ..
        } => {
            1 + properties
                .iter()
                .filter_map(|property| match &property.source {
                    PropertyValueSource::Expression(value) => {
                        Some(rvalue_class_temporary_capacity(value))
                    }
                    PropertyValueSource::ConstructorArgument(_)
                    | PropertyValueSource::ConstructorBody => None,
                })
                .sum::<usize>()
                + args
                    .iter()
                    .map(rvalue_class_temporary_capacity)
                    .sum::<usize>()
        }
        ClassExpression::Coalesce { left, right, .. } => {
            nullable_class_temporary_capacity(left) + class_expression_temporary_capacity(right)
        }
        ClassExpression::CollectionIndex { index, .. } => rvalue_class_temporary_capacity(index),
    }
}

fn nullable_scalar_class_temporary_capacity(value: &NullableScalarExpression) -> usize {
    match value {
        NullableScalarExpression::InlineClaim { value, .. } => {
            nullable_scalar_class_temporary_capacity(value)
        }
        NullableScalarExpression::Value(value) => value_class_temporary_capacity(value),
        NullableScalarExpression::Call { args, .. } => {
            args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableScalarExpression::EnumBacking { value, .. } => {
            nullable_scalar_class_temporary_capacity(value)
        }
        NullableScalarExpression::NullSafeProperty { object, .. } => {
            nullable_class_temporary_capacity(object)
        }
        NullableScalarExpression::NullSafeCall { object, args, .. } => {
            nullable_class_temporary_capacity(object)
                + args
                    .iter()
                    .map(rvalue_class_temporary_capacity)
                    .sum::<usize>()
        }
        NullableScalarExpression::Coalesce { left, right, .. } => {
            nullable_scalar_class_temporary_capacity(left)
                + nullable_scalar_class_temporary_capacity(right)
        }
        NullableScalarExpression::DictionaryGet { key, .. } => rvalue_class_temporary_capacity(key),
        NullableScalarExpression::CollectionIndexOf { value, .. } => {
            rvalue_class_temporary_capacity(value)
        }
        NullableScalarExpression::TryConvert { value, .. } => {
            integer_class_temporary_capacity(value)
        }
        NullableScalarExpression::StringIntrinsic(call) => {
            call.args.iter().map(rvalue_class_temporary_capacity).sum()
        }
        NullableScalarExpression::Parse { .. }
        | NullableScalarExpression::TransferGroupKey { .. }
        | NullableScalarExpression::Null(_)
        | NullableScalarExpression::Local { .. }
        | NullableScalarExpression::Property { .. }
        | NullableScalarExpression::Static { .. } => 0,
    }
}

fn nullable_class_temporary_capacity(value: &NullableClassExpression) -> usize {
    match value {
        NullableClassExpression::Upcast { value, .. } => nullable_class_temporary_capacity(value),
        NullableClassExpression::Class(value) => class_expression_temporary_capacity(value),
        NullableClassExpression::Call { args, .. } => {
            usize::from(value.owned_temporary_class().is_some())
                + args
                    .iter()
                    .map(rvalue_class_temporary_capacity)
                    .sum::<usize>()
        }
        NullableClassExpression::NullSafeCall { object, args, .. } => {
            usize::from(value.owned_temporary_class().is_some())
                + nullable_class_temporary_capacity(object)
                + args
                    .iter()
                    .map(rvalue_class_temporary_capacity)
                    .sum::<usize>()
        }
        NullableClassExpression::NullSafeProperty { object, .. } => {
            nullable_class_temporary_capacity(object)
        }
        NullableClassExpression::Coalesce { left, right, .. } => {
            nullable_class_temporary_capacity(left) + nullable_class_temporary_capacity(right)
        }
        NullableClassExpression::DictionaryGet { key, .. } => rvalue_class_temporary_capacity(key),
        NullableClassExpression::SharedPayload { reference, .. } => {
            usize::from(reference.owned_temporary().is_some())
                + nullable_shared_class_temporary_capacity(reference)
        }
        NullableClassExpression::Null(_)
        | NullableClassExpression::Local { .. }
        | NullableClassExpression::Property { .. } => 0,
    }
}

pub(crate) fn bool_class_temporary_capacity(value: &BoolExpression) -> usize {
    match value {
        BoolExpression::CancellationRequested { .. } | BoolExpression::NominalIs { .. } => 0,
        BoolExpression::Use { .. } => 0,
        BoolExpression::Compare { left, right, .. } => {
            value_class_temporary_capacity(left) + value_class_temporary_capacity(right)
        }
        BoolExpression::StringCompare { left, right, .. } => {
            string_class_temporary_capacity(left) + string_class_temporary_capacity(right)
        }
        BoolExpression::NullableStringCompare { left, right, .. } => {
            nullable_string_class_temporary_capacity(left)
                + nullable_string_class_temporary_capacity(right)
        }
        BoolExpression::ClassIdentityCompare { .. } => 0,
        BoolExpression::NullableErrorIsPresent(value) => {
            rvalue_class_temporary_capacity(&Rvalue::NullableInterface((**value).clone()))
        }
        BoolExpression::NullableScalarIsPresent(value) => {
            nullable_scalar_class_temporary_capacity(value)
        }
        BoolExpression::NullableClassIsPresent(value) => nullable_class_temporary_capacity(value),
        BoolExpression::ClassIs { value, .. } => nullable_class_temporary_capacity(value),
        BoolExpression::NullableCollectionIsPresent(value) => {
            nullable_collection_class_temporary_capacity(value)
        }
        BoolExpression::NullableByteRegionIsPresent(value) => {
            nullable_byte_region_class_temporary_capacity(value)
        }
        BoolExpression::NullableSharedReferenceIsPresent(value) => {
            nullable_shared_class_temporary_capacity(value)
        }
        BoolExpression::NullableWeakReferenceIsPresent(value) => {
            nullable_weak_class_temporary_capacity(value)
        }
        BoolExpression::NullableWritableSharedReferenceIsPresent(value) => {
            nullable_writable_shared_class_temporary_capacity(value)
        }
        BoolExpression::NullableWritableWeakReferenceIsPresent(value) => {
            nullable_writable_weak_class_temporary_capacity(value)
        }
        BoolExpression::NullableSharedReferenceAccessIsPresent(value) => {
            nullable_shared_access_class_temporary_capacity(value)
        }
        BoolExpression::NullableMixedIsPresent(value) => {
            nullable_mixed_class_temporary_capacity(value)
        }
        BoolExpression::NullablePayloadEnumIsPresent(value) => {
            nullable_payload_enum_class_temporary_capacity(value)
        }
        BoolExpression::NullableFunctionIsPresent(_) => 0,
        BoolExpression::NullableForeignAggregateIsPresent(value) => {
            nullable_foreign_aggregate_class_temporary_capacity(value)
        }
        BoolExpression::PayloadEnumCompare { left, right, .. } => {
            payload_enum_class_temporary_capacity(left)
                + payload_enum_class_temporary_capacity(right)
        }
        BoolExpression::NullablePayloadEnumCompare { left, right, .. } => {
            nullable_payload_enum_class_temporary_capacity(left)
                + nullable_payload_enum_class_temporary_capacity(right)
        }
        BoolExpression::PayloadEnumIsCase { .. } => 0,
        BoolExpression::Not(value) => bool_class_temporary_capacity(value),
        BoolExpression::Binary { left, right, .. } => {
            bool_class_temporary_capacity(left) + bool_class_temporary_capacity(right)
        }
        BoolExpression::Call { args, .. } => args.iter().map(rvalue_class_temporary_capacity).sum(),
        BoolExpression::Coalesce { left, right } => {
            nullable_scalar_class_temporary_capacity(left) + bool_class_temporary_capacity(right)
        }
        BoolExpression::CollectionHas { value, .. } => rvalue_class_temporary_capacity(value),
        BoolExpression::CollectionIsEmpty { .. } => 0,
        BoolExpression::CollectionEqual { .. } => 0,
        BoolExpression::MixedIs { mixed, .. } => mixed_class_temporary_capacity(mixed),
    }
}

fn format_class_temporary_capacity(format: &FormatExpression) -> usize {
    format
        .arguments
        .iter()
        .map(|argument| match argument {
            FormatArgument::Value(value) => value_class_temporary_capacity(value),
            FormatArgument::String(value) | FormatArgument::ClassDisplay(value) => {
                string_class_temporary_capacity(value)
            }
        })
        .sum()
}

impl fmt::Display for Program {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self
            .classes
            .iter()
            .any(|class| !class.virtual_methods.is_empty())
        {
            writeln!(formatter, "class hierarchy:")?;
            for class in &self.classes {
                writeln!(
                    formatter,
                    "    class#{} {} parent {:?} ancestors {:?} vtable {:?}",
                    class.id.0, class.name, class.parent, class.ancestors, class.virtual_methods
                )?;
            }
            writeln!(formatter)?;
        }
        if !self.function_types.is_empty() {
            writeln!(formatter, "function types:")?;
            for function_type in &self.function_types {
                writeln!(formatter, "    {function_type}")?;
            }
            writeln!(formatter)?;
        }
        if !self.closure_environment_layouts.is_empty() {
            writeln!(formatter, "closure environments:")?;
            for layout in &self.closure_environment_layouts {
                writeln!(formatter, "    {layout}")?;
            }
            writeln!(formatter)?;
        }
        if !self.closure_descriptors.is_empty() {
            writeln!(formatter, "closure descriptors:")?;
            for descriptor in &self.closure_descriptors {
                writeln!(formatter, "    {descriptor}")?;
            }
            writeln!(formatter)?;
        }
        for (index, function) in self.functions.iter().enumerate() {
            if index > 0 {
                writeln!(formatter)?;
            }
            write!(formatter, "{function}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Function {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.owns_diagnostic_frame() {
            write!(formatter, "diagnostic-frame {:?} ", self.diagnostic_frame)?;
        }
        if let Some(slot) = self.virtual_slot {
            write!(formatter, "virtual-slot#{slot} ")?;
        }
        write!(formatter, "function {}(", self.name)?;
        for (index, parameter) in self.params.iter().enumerate() {
            if index > 0 {
                write!(formatter, ", ")?;
            }
            if let Some(local) = self
                .locals
                .get(parameter.0)
                .filter(|local| local.id == *parameter)
            {
                write!(formatter, "${}: {}", local.name, local.ty)?;
            } else {
                write!(formatter, "local{}", parameter.0)?;
            }
        }
        writeln!(formatter, "): {} {{", self.return_type)?;
        if !self.required_checked_effects.is_empty()
            || !self.ambient_checked_effects.is_empty()
            || !self.test_assertion_checked_effects.is_empty()
        {
            writeln!(
                formatter,
                "effects required {:?} ambient {:?} test-assertion {:?} complete {:?}",
                self.required_checked_effects,
                self.ambient_checked_effects,
                self.test_assertion_checked_effects,
                self.checked_effects
            )?;
        }
        if !self.locals.is_empty() {
            writeln!(formatter, "locals:")?;
            for local in &self.locals {
                writeln!(formatter, "    {local}")?;
            }
        }
        for block in &self.blocks {
            write!(formatter, "{block}")?;
        }
        write!(formatter, "{}", self.structure)?;
        writeln!(formatter, "}}")
    }
}

impl fmt::Display for ReturnType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReturnType::Value(ty) => write!(formatter, "{ty}"),
            ReturnType::Void => write!(formatter, "void"),
        }
    }
}

impl fmt::Display for FunctionType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "function-type#{} {:?} function(",
            self.id.0, self.invocation_mode
        )?;
        for (index, parameter) in self.parameters.iter().enumerate() {
            if index > 0 {
                write!(formatter, ", ")?;
            }
            write!(formatter, "{:?} {}", parameter.mode, parameter.ty)?;
        }
        write!(formatter, "): {}", self.return_type)?;
        if !self.checked_effects.is_empty() {
            write!(formatter, " throws {:?}", self.checked_effects)?;
        }
        if !self.ambient_checked_effects.is_empty() {
            write!(formatter, " ambient {:?}", self.ambient_checked_effects)?;
        }
        if let Some(return_borrow) = self.return_borrow {
            write!(formatter, " borrow {:?}", return_borrow)?;
        }
        Ok(())
    }
}

impl fmt::Display for ClosureDescriptor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "descriptor#{} {} type#{} function{} environment {}",
            self.id.0,
            self.debug_identity,
            self.function_type.0,
            self.entry_function.0,
            self.environment_layout
                .map(|layout| format!("layout#{}", layout.0))
                .unwrap_or_else(|| "none".to_string())
        )
    }
}

impl fmt::Display for ClosureEnvironmentLayout {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "layout#{} fields [", self.id.0)?;
        for (index, field) in self.fields.iter().enumerate() {
            if index > 0 {
                write!(formatter, ", ")?;
            }
            write!(
                formatter,
                "field#{} logical={} physical={} {:?} {}",
                field.id.0, field.logical_index, field.physical_index, field.storage, field.ty
            )?;
        }
        write!(formatter, "] release {:?}", self.logical_release_order)
    }
}

impl fmt::Display for Local {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let role = if self.synthetic {
            "temp"
        } else if self.writable {
            "writable"
        } else {
            "readonly"
        };
        let name = if self.synthetic {
            self.name.clone()
        } else {
            format!("${}", self.name)
        };
        write!(
            formatter,
            "local{} {} {}: {}",
            self.id.0, role, name, self.ty
        )
    }
}

impl fmt::Display for RegionType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.array {
            None => write!(formatter, "{}", self.access.source_name()),
            Some(array) => write!(
                formatter,
                "{}<collection#{}>",
                self.access.array_source_name(),
                array.0
            ),
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Scalar(ty) => write!(formatter, "{ty}"),
            Type::String => write!(formatter, "string"),
            Type::Region(region) => write!(formatter, "{region}"),
            Type::NullableRegion(region) => write!(formatter, "?{region}"),
            Type::Mixed => write!(formatter, "mixed"),
            Type::NullableScalar(ty) => write!(formatter, "?{ty}"),
            Type::NullableString => write!(formatter, "?string"),
            Type::NullableMixed => write!(formatter, "?mixed"),
            Type::Interface(InterfaceTypeId::ERROR) => write!(formatter, "Error"),
            Type::NullableInterface(InterfaceTypeId::ERROR) => write!(formatter, "?Error"),
            Type::Interface(interface) => write!(formatter, "interface#{}", interface.0),
            Type::NullableInterface(interface) => write!(formatter, "?interface#{}", interface.0),
            Type::Class(class) => write!(formatter, "class#{}", class.0),
            Type::NullableClass(class) => write!(formatter, "?class#{}", class.0),
            Type::SharedReference(payload) => write!(formatter, "shared<{payload}>"),
            Type::WeakReference(payload) => write!(formatter, "weak<{payload}>"),
            Type::NullableSharedReference(class) => {
                write!(formatter, "?shared<{class}>")
            }
            Type::NullableWeakReference(class) => {
                write!(formatter, "?weak<{class}>")
            }
            Type::WritableSharedReference(payload) => {
                write!(formatter, "writable-shared<{payload}>")
            }
            Type::WritableWeakReference(payload) => {
                write!(formatter, "writable-weak<{payload}>")
            }
            Type::NullableWritableSharedReference(payload) => {
                write!(formatter, "?writable-shared<{payload}>")
            }
            Type::NullableWritableWeakReference(payload) => {
                write!(formatter, "?writable-weak<{payload}>")
            }
            Type::ReadonlySharedReferenceAccess(payload) => {
                write!(formatter, "readonly-shared-access<{payload}>")
            }
            Type::WritableSharedReferenceAccess(payload) => {
                write!(formatter, "writable-shared-access<{payload}>")
            }
            Type::NullableReadonlySharedReferenceAccess(payload) => {
                write!(formatter, "?readonly-shared-access<{payload}>")
            }
            Type::NullableWritableSharedReferenceAccess(payload) => {
                write!(formatter, "?writable-shared-access<{payload}>")
            }
            Type::Collection(collection) => write!(formatter, "collection#{}", collection.0),
            Type::NullableCollection(collection) => {
                write!(formatter, "?collection#{}", collection.0)
            }
            Type::PayloadEnum(ty) => write!(formatter, "payload-enum#{}", ty.id.0),
            Type::NullablePayloadEnum(ty) => {
                write!(formatter, "?payload-enum#{}", ty.id.0)
            }
            Type::ForeignAggregate(ty) => write!(formatter, "foreign-aggregate#{}", ty.id.0),
            Type::NullableForeignAggregate(ty) => {
                write!(formatter, "?foreign-aggregate#{}", ty.id.0)
            }
            Type::Function(function_type) => {
                write!(formatter, "function-type#{}", function_type.0)
            }
            Type::NullableFunction(function_type) => {
                write!(formatter, "?function-type#{}", function_type.0)
            }
            Type::ClosureEnvironment(layout) => match layout {
                Some(layout) => write!(formatter, "closure-environment#{}", layout.0),
                None => formatter.write_str("closure-environment<empty>"),
            },
        }
    }
}

impl fmt::Display for SharedPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Class(class) => write!(formatter, "class#{}", class.0),
            Self::Collection(collection) => write!(formatter, "collection#{}", collection.0),
            Self::Interface(interface) => write!(formatter, "interface#{}", interface.0),
        }
    }
}

impl fmt::Display for BasicBlock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "block{}:", self.id.0)?;
        for statement in &self.statements {
            writeln!(formatter, "    {statement}")?;
        }
        writeln!(formatter, "    {}", self.terminator)
    }
}

impl fmt::Display for Operand {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RegionLength(local) => write!(formatter, "region_length(local{})", local.0),
            Self::RegionIndex { region, index, .. } => {
                write!(formatter, "region local{}[{index}]", region.0)
            }
            Operand::CollectionIteratorPosition { receiver, vtable } => write!(
                formatter,
                "iterator_position(local{}, vtable#{})",
                receiver.0, vtable.0
            ),
            Operand::Scalar(value) => write!(formatter, "{value}"),
            Operand::Constant { constant, value } => {
                write!(formatter, "constant{}({value})", constant.0)
            }
            Operand::Local(id) => write!(formatter, "local{}", id.0),
            Operand::NullablePayload(id) => write!(formatter, "payload(local{})", id.0),
            Operand::Static(id) => write!(formatter, "static{}", id.0),
            Operand::Property { object, property } => {
                write!(
                    formatter,
                    "local{}->property#{}:{}",
                    object.0, property.class.0, property.index
                )
            }
            Operand::CollectionLength(local) => {
                write!(formatter, "length(local{})", local.0)
            }
            Operand::CollectionIndex {
                collection, index, ..
            } => {
                write!(formatter, "local{}[{index}]", collection.0)
            }
            Operand::CollectionKeyAt {
                index_span: _,
                collection,
                offset,
            } => {
                write!(formatter, "key_at(local{}, {offset})", collection.0)
            }
            Operand::MixedPayload { mixed, tag } => {
                write!(formatter, "mixed_payload<{tag}>(local{})", mixed.0)
            }
            Operand::StringIntrinsic(call) => write!(formatter, "{call}"),
        }
    }
}

impl fmt::Display for Rvalue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Region(value) => write!(formatter, "{value}"),
            Self::NullableRegion(value) => write!(formatter, "{value}"),
            Self::Interface(InterfaceExpression {
                value: InterfaceValue::FromValue { value, vtable },
                ..
            }) => write!(formatter, "erase {value} with vtable#{}", vtable.0),
            Self::Interface(InterfaceExpression {
                value: InterfaceValue::NewCollectionIterator { source, vtable },
                ..
            }) => write!(
                formatter,
                "collection_iterator local{} with vtable#{}",
                source.0, vtable.0
            ),
            Self::Interface(InterfaceExpression {
                value: InterfaceValue::SharedPayload { local },
                ..
            }) => write!(formatter, "shared_interface_payload local{}", local.0),
            Self::NullableInterface(NullableInterfaceExpression {
                value: NullableInterfaceValue::SharedPayload { local },
                ..
            }) => write!(
                formatter,
                "nullable_shared_interface_payload local{}",
                local.0
            ),
            Self::Interface(InterfaceExpression {
                value:
                    InterfaceValue::NarrowedLocal {
                        local,
                        interface,
                        transfer,
                    },
                ..
            }) => write!(
                formatter,
                "{}narrow_interface local{} as interface#{}",
                if *transfer { "move " } else { "" },
                local.0,
                interface.0
            ),
            Rvalue::Interface(InterfaceExpression {
                value: InterfaceValue::Upcast { source, interface },
                ..
            }) => {
                write!(
                    formatter,
                    "upcast ({}) to interface#{}",
                    Rvalue::Interface(*source.clone()),
                    interface.0
                )
            }
            Rvalue::NullableInterface(NullableInterfaceExpression {
                value: NullableInterfaceValue::Upcast { source, interface },
                ..
            }) => {
                write!(
                    formatter,
                    "upcast ({}) to ?interface#{}",
                    Rvalue::NullableInterface(*source.clone()),
                    interface.0
                )
            }
            Rvalue::Value(expression) => write!(formatter, "{expression}"),
            Rvalue::String(value) => write!(formatter, "{value}"),
            Rvalue::NullableScalar(value) => write!(formatter, "{value}"),
            Rvalue::NullableString(value) => write!(formatter, "{value}"),
            Rvalue::Mixed(value) => write!(formatter, "{value}"),
            Rvalue::NullableMixed(value) => write!(formatter, "{value}"),
            Rvalue::Interface(InterfaceExpression {
                value: InterfaceValue::Local { local, transfer },
                ..
            }) => write!(
                formatter,
                "{}Error local{}",
                if *transfer { "move " } else { "borrow " },
                local.0
            ),
            Rvalue::Interface(InterfaceExpression {
                value: InterfaceValue::NullableLocalAssumeNonNull { local, transfer },
                ..
            }) => {
                write!(
                    formatter,
                    "{}nonnull ?Error local{}",
                    if *transfer { "move " } else { "borrow " },
                    local.0
                )
            }
            Rvalue::Interface(InterfaceExpression {
                value: InterfaceValue::FromClass { object, vtable },
                ..
            }) => {
                write!(formatter, "erase {object} with vtable#{}", vtable.0)
            }
            Rvalue::Interface(InterfaceExpression {
                value: InterfaceValue::FromNullableClass { object, vtable },
                ..
            }) => {
                write!(
                    formatter,
                    "erase nullable {object} with vtable#{}",
                    vtable.0
                )
            }
            Rvalue::Interface(InterfaceExpression {
                value:
                    InterfaceValue::Property {
                        object,
                        property,
                        transfer,
                    },
                ..
            }) => write!(
                formatter,
                "{}local{}->property#{}:{} as Error",
                if *transfer { "move " } else { "borrow " },
                object.0,
                property.class.0,
                property.index
            ),
            Rvalue::Interface(InterfaceExpression {
                value: InterfaceValue::Call { function, args, .. },
                ..
            }) => {
                write!(formatter, "call fn{}({args:?}) as Error", function.0)
            }
            Rvalue::Interface(InterfaceExpression {
                value:
                    InterfaceValue::CollectionIndex {
                        collection,
                        index,
                        remove,
                        ..
                    },
                ..
            }) => write!(
                formatter,
                "{}local{}[{index}] as Error",
                if *remove { "remove " } else { "borrow " },
                collection.0
            ),
            Rvalue::NullableInterface(NullableInterfaceExpression {
                value: NullableInterfaceValue::Null,
                ..
            }) => {
                write!(formatter, "null as ?Error")
            }
            Rvalue::NullableInterface(NullableInterfaceExpression {
                value: NullableInterfaceValue::Present(value),
                ..
            }) => {
                write!(formatter, "some({})", Rvalue::error(value.clone()))
            }
            Rvalue::NullableInterface(NullableInterfaceExpression {
                value: NullableInterfaceValue::Local { local, transfer },
                ..
            }) => write!(
                formatter,
                "{}?Error local{}",
                if *transfer { "move " } else { "borrow " },
                local.0
            ),
            Rvalue::NullableInterface(NullableInterfaceExpression {
                value:
                    NullableInterfaceValue::Property {
                        object,
                        property,
                        transfer,
                    },
                ..
            }) => write!(
                formatter,
                "{}local{}->property#{}:{} as ?Error",
                if *transfer { "move " } else { "borrow " },
                object.0,
                property.class.0,
                property.index
            ),
            Rvalue::NullableInterface(NullableInterfaceExpression {
                value: NullableInterfaceValue::Call { function, args, .. },
                ..
            }) => {
                write!(formatter, "call fn{}({args:?}) as ?Error", function.0)
            }
            Rvalue::NullableInterface(NullableInterfaceExpression {
                value:
                    NullableInterfaceValue::DictionaryGet {
                        collection, key, ..
                    },
                ..
            }) => write!(formatter, "local{}->get({key}) as ?Error", collection.0),
            Rvalue::NullableInterface(NullableInterfaceExpression {
                value:
                    NullableInterfaceValue::CollectionIndex {
                        collection,
                        index,
                        remove,
                        ..
                    },
                ..
            }) => write!(
                formatter,
                "{}local{}[{index}] as ?Error",
                if *remove { "remove " } else { "borrow " },
                collection.0
            ),
            Rvalue::Class(value) => write!(formatter, "{value}"),
            Rvalue::NullableClass(value) => write!(formatter, "{value}"),
            Rvalue::SharedReference(value) => write!(formatter, "{value}"),
            Rvalue::WeakReference(value) => write!(formatter, "{value}"),
            Rvalue::NullableSharedReference(value) => write!(formatter, "{value}"),
            Rvalue::NullableWeakReference(value) => write!(formatter, "{value}"),
            Rvalue::WritableSharedReference(value) => {
                write!(formatter, "writable_shared<{:?}>", value.payload())
            }
            Rvalue::WritableWeakReference(value) => {
                write!(formatter, "writable_weak<{:?}>", value.payload())
            }
            Rvalue::NullableWritableSharedReference(value) => {
                write!(formatter, "?writable_shared<{:?}>", value.payload())
            }
            Rvalue::NullableWritableWeakReference(value) => {
                write!(formatter, "?writable_weak<{:?}>", value.payload())
            }
            Rvalue::SharedReferenceAccess(value) => {
                write!(formatter, "shared_access<{:?}>", value.payload())
            }
            Rvalue::NullableSharedReferenceAccess(value) => {
                write!(formatter, "?shared_access<{:?}>", value.payload())
            }
            Rvalue::Collection(value) => write!(formatter, "{value}"),
            Rvalue::NullableCollection(value) => {
                write!(formatter, "?collection#{}", value.collection().0)
            }
            Rvalue::PayloadEnum(value) => write!(formatter, "payload-enum#{}", value.ty().id.0),
            Rvalue::NullablePayloadEnum(value) => {
                write!(formatter, "?payload-enum#{}", value.ty().id.0)
            }
            Rvalue::Function(value) => write!(formatter, "{value}"),
            Rvalue::NullableFunction(value) => write!(formatter, "{value}"),
            Rvalue::ForeignAggregate(value) => write!(formatter, "{value}"),
            Rvalue::NullableForeignAggregate(value) => write!(formatter, "{value}"),
        }
    }
}

impl fmt::Display for FunctionExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Create {
                descriptor,
                captures,
                ..
            } => {
                write!(formatter, "create closure descriptor#{} [", descriptor.0)?;
                for (index, capture) in captures.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, ", ")?;
                    }
                    match capture {
                        ClosureCaptureOperand::BorrowLocal { local, writable } => write!(
                            formatter,
                            "{}borrow local{}",
                            if *writable { "writable " } else { "readonly " },
                            local.0
                        )?,
                        ClosureCaptureOperand::CopyValue(value) => {
                            write!(formatter, "copy {value}")?
                        }
                        ClosureCaptureOperand::MoveValue(value) => {
                            write!(formatter, "move {value}")?
                        }
                    }
                }
                formatter.write_str("]")
            }
            Self::Local {
                local, transfer, ..
            } => write!(
                formatter,
                "{} function local{}",
                if *transfer { "move" } else { "borrow" },
                local.0
            ),
            Self::Property {
                object, property, ..
            } => write!(
                formatter,
                "function local{}->property{}",
                object.0, property.index
            ),
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::CollectionIndex {
                collection,
                index,
                positional,
                remove,
                ..
            } => write!(
                formatter,
                "{}function local{}[{}{}]",
                if *remove { "remove " } else { "borrow " },
                collection.0,
                if *positional { "offset " } else { "" },
                index
            ),
            Self::MixedPayload {
                mixed, transfer, ..
            } => write!(
                formatter,
                "{} function payload from mixed local{}",
                if *transfer { "move" } else { "borrow" },
                mixed.0
            ),
            Self::AssumePresent { value, .. } => write!(formatter, "nonnull({value})"),
        }
    }
}

impl fmt::Display for NullableFunctionExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null { .. } => formatter.write_str("null function"),
            Self::Present(value) => write!(formatter, "present({value})"),
            Self::Local {
                local, transfer, ..
            } => write!(
                formatter,
                "{} ?function local{}",
                if *transfer { "move" } else { "borrow" },
                local.0
            ),
            Self::Property {
                object, property, ..
            } => write!(
                formatter,
                "?function local{}->property{}",
                object.0, property.index
            ),
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::DictionaryGet {
                collection,
                key,
                access,
                ..
            } => write!(
                formatter,
                "?function {:?} local{}[{key}]",
                access, collection.0
            ),
            Self::CollectionIndex {
                collection,
                index,
                positional,
                remove,
                ..
            } => write!(
                formatter,
                "{}?function local{}[{}{}]",
                if *remove { "remove " } else { "borrow " },
                collection.0,
                if *positional { "offset " } else { "" },
                index
            ),
        }
    }
}

impl fmt::Display for RegionExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CollectionIndex {
                collection,
                index,
                positional,
                remove,
                ..
            } => write!(
                formatter,
                "{}local{}[{}{}]",
                if *remove { "remove " } else { "" },
                collection.0,
                if *positional { "position " } else { "" },
                index
            ),
            Self::Region {
                kind,
                source,
                offset,
                length,
                ..
            } => write!(formatter, "{kind}({source}, {offset}, {length})"),
            Self::Foreign {
                kind,
                owner,
                data,
                length,
            } => write!(
                formatter,
                "{kind} foreign({owner}, local{}, local{})",
                data.0, length.0
            ),
            Self::Local {
                local, transfer, ..
            } => write!(
                formatter,
                "{}local{}",
                if *transfer { "move " } else { "" },
                local.0
            ),
            Self::Call { function, args, .. } => write!(
                formatter,
                "call function#{}({})",
                function.0,
                args.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::AssumePresent { value, .. } => write!(formatter, "present({value})"),
            Self::Coalesce { left, right, .. } => write!(formatter, "({left} ?? {right})"),
        }
    }
}

impl fmt::Display for NullableRegionExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CollectionIndex {
                collection,
                index,
                positional,
                remove,
                ..
            } => write!(
                formatter,
                "{}local{}[{}{}]",
                if *remove { "remove " } else { "" },
                collection.0,
                if *positional { "position " } else { "" },
                index
            ),
            Self::CollectionGet {
                collection,
                key,
                access,
                ..
            } => write!(formatter, "local{}->{access:?}({key})", collection.0),
            Self::Null { .. } => write!(formatter, "null"),
            Self::Present(value) => write!(formatter, "{value}"),
            Self::Local {
                local, transfer, ..
            } => write!(
                formatter,
                "{}local{}",
                if *transfer { "move " } else { "" },
                local.0
            ),
            Self::Call { function, args, .. } => write!(
                formatter,
                "call function#{}({})",
                function.0,
                args.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

impl fmt::Display for CollectionExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InterfaceReceiver {
                receiver, vtable, ..
            } => write!(
                formatter,
                "collection_receiver local{} vtable#{}",
                receiver.0, vtable.0
            ),
            Self::IteratorSource {
                receiver, vtable, ..
            } => write!(
                formatter,
                "iterator_source local{} vtable#{}",
                receiver.0, vtable.0
            ),
            Self::Local {
                local,
                transfer: true,
                ..
            } => write!(formatter, "move local{}", local.0),
            Self::Local {
                local,
                transfer: false,
                ..
            } => write!(formatter, "borrow local{}", local.0),
            Self::Literal {
                collection,
                entries,
            } => {
                write!(formatter, "collection#{}[", collection.0)?;
                for (index, entry) in entries.iter().enumerate() {
                    if index != 0 {
                        formatter.write_str(", ")?;
                    }
                    if let Some(key) = &entry.key {
                        write!(formatter, "{key} => ")?;
                    }
                    write!(formatter, "{}", entry.value)?;
                }
                formatter.write_str("]")
            }
            Self::Fill {
                collection,
                value,
                count,
                ..
            } => write!(formatter, "collection#{}[{value}; {count}]", collection.0),
            Self::ConstructionCapacity {
                collection, count, ..
            } => write!(formatter, "reserve collection#{}[{count}]", collection.0),
            Self::FinishConstruction { source, .. } => {
                write!(formatter, "finish collection local{}", source.0)
            }
            Self::Index {
                source,
                index,
                transfer,
                ..
            } => write!(
                formatter,
                "{} local{}[{index}]",
                if *transfer { "move" } else { "borrow" },
                source.0
            ),
            Self::Property {
                object, property, ..
            } => write!(
                formatter,
                "borrow local{}->property{}",
                object.0, property.index
            ),
            Self::SharedAccessPayload {
                collection,
                access,
                writable,
            } => write!(
                formatter,
                "{}_access_payload(local{}): collection#{}",
                if *writable { "writable" } else { "readonly" },
                access.0,
                collection.0
            ),
            Self::From {
                source, transfer, ..
            } => write!(
                formatter,
                "Set::from({} local{})",
                if *transfer { "move" } else { "borrow" },
                source.0
            ),
            Self::FromBytes { source, .. } => {
                write!(formatter, "local{}->toArray()", source.0)
            }
            Self::BytesFromArray { source, .. } => {
                write!(formatter, "Bytes::fromArray(local{})", source.0)
            }
            Self::BytesAllocate { length, .. } => {
                write!(formatter, "Bytes::allocate({length})")
            }
            Self::ReadFileBytes { path, .. } => write!(formatter, "read_file_bytes({path})"),
            Self::ReadStdinBytes { .. } => formatter.write_str("read_stdin_bytes()"),
            Self::ForeignString {
                collection, text, ..
            } => write!(
                formatter,
                "foreign_string collection#{}({text})",
                collection.0
            ),
            Self::StringIntrinsic(call) => write!(formatter, "{call}"),
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
        }
    }
}

impl fmt::Display for ClassExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Upcast { class, value } => {
                write!(formatter, "upcast ({value}) as class#{}", class.0)
            }
            Self::FileReadinessSource { class, file } => write!(
                formatter,
                "borrow readiness_source local{} as class#{}",
                file.0, class.0
            ),
            Self::StandardReadinessSource {
                class,
                stream,
                borrowed_from,
            } => write!(
                formatter,
                "borrow {stream:?} readiness_source local{} as class#{}",
                borrowed_from.0, class.0
            ),
            Self::InterfacePayload {
                class,
                local,
                transfer,
            } => write!(
                formatter,
                "{}interface_payload local{} as class#{}",
                if *transfer { "move " } else { "" },
                local.0,
                class.0
            ),
            Self::InterfaceReceiver {
                class,
                receiver,
                vtable,
                transfer,
            } => write!(
                formatter,
                "{} interface local{} as class#{} via vtable#{}",
                if *transfer { "move" } else { "borrow" },
                receiver.0,
                class.0,
                vtable.0
            ),
            Self::Local {
                local,
                transfer: true,
                ..
            } => write!(formatter, "move local{}", local.0),
            Self::Local {
                local,
                transfer: false,
                ..
            } => write!(formatter, "borrow local{}", local.0),
            Self::Property {
                object, property, ..
            } => write!(
                formatter,
                "borrow local{}->property#{}:{}",
                object.0, property.class.0, property.index
            ),
            Self::Call {
                class, function, ..
            } => {
                write!(formatter, "call fn{} -> class#{}", function.0, class.0)
            }
            Self::New { class, .. } => write!(formatter, "new class#{}", class.0),
            Self::NullableLocalAssumeNonNull {
                class,
                local,
                transfer,
            } => write!(
                formatter,
                "{} nonnull(local{}): class#{}",
                if *transfer { "move" } else { "borrow" },
                local.0,
                class.0
            ),
            Self::Coalesce { left, right, .. } => write!(formatter, "({left} ?? {right})"),
            Self::CollectionIndex {
                index_span: _,
                positional: _,
                class,
                collection,
                index,
                transfer,
            } => write!(
                formatter,
                "{} local{}[{index}]: class#{}",
                if *transfer { "move" } else { "borrow" },
                collection.0,
                class.0
            ),
            Self::MixedPayload {
                class,
                mixed,
                transfer,
            } => write!(
                formatter,
                "{} mixed_payload<class#{}>(local{})",
                if *transfer { "move" } else { "borrow" },
                class.0,
                mixed.0
            ),
            Self::SharedPayload { class, reference } => {
                write!(formatter, "payload({reference}): class#{}", class.0)
            }
            Self::SharedAccessPayload {
                class,
                access,
                writable,
            } => write!(
                formatter,
                "{}_access_payload(local{}): class#{}",
                if *writable { "writable" } else { "readonly" },
                access.0,
                class.0
            ),
        }
    }
}

impl fmt::Display for SharedReferenceExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::New { payload, .. } => write!(formatter, "shared new {payload}"),
            Self::Local {
                local, transfer, ..
            } => write!(
                formatter,
                "{} shared local{}",
                if *transfer { "move" } else { "borrow" },
                local.0
            ),
            Self::NullableLocalAssumeNonNull {
                local, transfer, ..
            } => write!(
                formatter,
                "{} present nullable shared local{}",
                if *transfer { "move" } else { "borrow" },
                local.0
            ),
            Self::Property {
                object, property, ..
            } => write!(
                formatter,
                "borrow local{}->property{}",
                object.0, property.index
            ),
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::Share { value, .. } => write!(formatter, "share({value})"),
            Self::Coalesce { left, right, .. } => write!(formatter, "({left} ?? {right})"),
            Self::CollectionIndex {
                collection, index, ..
            } => write!(formatter, "local{}[{index}]", collection.0),
        }
    }
}

impl fmt::Display for WeakReferenceExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local {
                local, transfer, ..
            } => write!(
                formatter,
                "{} weak local{}",
                if *transfer { "move" } else { "borrow" },
                local.0
            ),
            Self::NullableLocalAssumeNonNull {
                local, transfer, ..
            } => write!(
                formatter,
                "{} present nullable weak local{}",
                if *transfer { "move" } else { "borrow" },
                local.0
            ),
            Self::Property {
                object, property, ..
            } => write!(
                formatter,
                "borrow local{}->property{}",
                object.0, property.index
            ),
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::Create { value, .. } => write!(formatter, "weak({value})"),
            Self::Coalesce { left, right, .. } => write!(formatter, "({left} ?? {right})"),
            Self::CollectionIndex {
                collection, index, ..
            } => write!(formatter, "local{}[{index}]", collection.0),
        }
    }
}

impl fmt::Display for NullableSharedReferenceExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null(payload) => write!(formatter, "null: ?shared<{payload}>"),
            Self::Shared(value) => write!(formatter, "some({value})"),
            Self::Local { local, .. } => write!(formatter, "local{}", local.0),
            Self::Property {
                object, property, ..
            } => write!(formatter, "local{}->property{}", object.0, property.index),
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::Acquire { value, .. } => write!(formatter, "acquire({value})"),
            Self::NullSafeShare { value, .. } => write!(formatter, "null_safe_share({value})"),
            Self::NullSafeAcquire { value, .. } => {
                write!(formatter, "null_safe_acquire({value})")
            }
            Self::Coalesce { left, right, .. } => write!(formatter, "({left} ?? {right})"),
            Self::DictionaryGet {
                collection, key, ..
            } => write!(formatter, "local{}.get({key})", collection.0),
            Self::CollectionIndex {
                collection, index, ..
            } => write!(formatter, "local{}[{index}]", collection.0),
        }
    }
}

impl fmt::Display for NullableWeakReferenceExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null(payload) => write!(formatter, "null: ?weak<{payload}>"),
            Self::Weak(value) => write!(formatter, "some({value})"),
            Self::Local { local, .. } => write!(formatter, "local{}", local.0),
            Self::Property {
                object, property, ..
            } => write!(formatter, "local{}->property{}", object.0, property.index),
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::NullSafeCreate { value, .. } => {
                write!(formatter, "null_safe_create_weak({value})")
            }
            Self::Coalesce { left, right, .. } => write!(formatter, "({left} ?? {right})"),
            Self::DictionaryGet {
                collection, key, ..
            } => write!(formatter, "local{}.get({key})", collection.0),
            Self::CollectionIndex {
                collection, index, ..
            } => write!(formatter, "local{}[{index}]", collection.0),
        }
    }
}

impl fmt::Display for MixedTag {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool => formatter.write_str("bool"),
            Self::Enum(enum_id) => write!(formatter, "enum#{}", enum_id.0),
            Self::Inline(ty) => formatter.write_str(ty.name()),
            Self::Integer(ty) => write!(formatter, "{ty}"),
            Self::Float(ty) => write!(formatter, "{ty}"),
            Self::String => formatter.write_str("string"),
            Self::Function(ty) => write!(formatter, "function-type#{}", ty.0),
            Self::Class(class) => write!(formatter, "class#{}", class.0),
            Self::Interface(interface) => write!(formatter, "interface#{}", interface.0),
            Self::PayloadEnum(ty) => write!(formatter, "payload-enum#{}", ty.id.0),
            Self::Pointer(ty) => write!(formatter, "pointer-type#{}", ty.0),
            Self::ForeignAggregate(ty) => write!(formatter, "foreign-aggregate#{}", ty.id.0),
            Self::Boundary(boundary) => write!(formatter, "c-boundary:{boundary:?}"),
        }
    }
}

impl fmt::Display for MixedExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => formatter.write_str("null"),
            Self::Local {
                local,
                transfer: true,
            } => write!(formatter, "move mixed local{}", local.0),
            Self::Local {
                local,
                transfer: false,
            } => write!(formatter, "borrow mixed local{}", local.0),
            Self::Property { object, property } => write!(
                formatter,
                "borrow local{}->property#{}:{}",
                object.0, property.class.0, property.index
            ),
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::BoxValue { value, tag } => write!(formatter, "mixed<{tag}>({value})"),
            Self::BoxForeignAggregate(value) => write!(formatter, "mixed({value})"),
            Self::BoxString { value, .. } => write!(formatter, "mixed({value})"),
            Self::BoxFunction { value, .. } => write!(formatter, "mixed({value})"),
            Self::BoxClass { value, .. } => write!(formatter, "mixed({value})"),
            Self::BoxInterface { value, .. } => {
                write!(formatter, "mixed({})", Rvalue::Interface((**value).clone()))
            }
            Self::BoxPayloadEnum { value } => {
                write!(formatter, "mixed(payload-enum#{})", value.ty().id.0)
            }
            Self::CollectionIndex {
                index_span: _,
                positional: _,
                collection,
                index,
                transfer,
                remove,
            } => write!(
                formatter,
                "{} mixed local{}[{index}]",
                if *remove {
                    "remove"
                } else if *transfer {
                    "move"
                } else {
                    "borrow"
                },
                collection.0
            ),
        }
    }
}

impl fmt::Display for NullableMixedExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CollectionGet {
                collection,
                key,
                access,
                ..
            } => write!(formatter, "local{}.{access:?}({key})", collection.0),
            Self::Null => formatter.write_str("null"),
            Self::Mixed(value) => write!(formatter, "some({value})"),
            Self::BoxNullablePayloadEnum(value) => {
                write!(formatter, "mixed(?payload-enum#{})", value.ty().id.0)
            }
            Self::Local {
                local,
                transfer: true,
            } => write!(formatter, "move ?mixed local{}", local.0),
            Self::Local {
                local,
                transfer: false,
            } => write!(formatter, "borrow ?mixed local{}", local.0),
            Self::CollectionIndex {
                collection,
                index,
                transfer,
                remove,
                ..
            } => write!(
                formatter,
                "{} ?mixed local{}[{index}]",
                if *remove {
                    "remove"
                } else if *transfer {
                    "move"
                } else {
                    "borrow"
                },
                collection.0
            ),
            Self::Property { object, property } => write!(
                formatter,
                "borrow local{}->property#{}:{}",
                object.0, property.class.0, property.index
            ),
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::Coalesce { left, right, .. } => write!(formatter, "({left} ?? {right})"),
        }
    }
}

impl fmt::Display for ScalarType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Integer(ty) => write!(formatter, "{ty}"),
            Self::Float(ty) => write!(formatter, "{ty}"),
            Self::Bool => formatter.write_str("bool"),
            Self::Enum(enum_id) => write!(formatter, "enum#{}", enum_id.0),
            Self::Inline(ty) => formatter.write_str(ty.name()),
        }
    }
}

impl fmt::Display for ScalarValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Integer(value) => write!(formatter, "{value}: {}", value.ty),
            Self::Float(value) => match value.ty {
                FloatType::Float32 => write!(formatter, "0x{:08x}: float32", value.bits),
                FloatType::Float64 => write!(formatter, "0x{:016x}: float", value.bits),
            },
            Self::Bool(value) => write!(formatter, "{value}: bool"),
            Self::Inline(value) => write!(formatter, "0x{:016x}: {}", value.bits, value.ty.name()),
            Self::Enum(value) => write!(
                formatter,
                "enum#{}::case{}",
                value.enum_id.0, value.case_id.index
            ),
        }
    }
}

impl fmt::Display for ValueExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Integer(value) => write!(formatter, "{value}"),
            Self::Float(value) => write!(formatter, "{value}"),
            Self::Bool(value) => write!(formatter, "{value}"),
            Self::Enum(value) => write!(formatter, "{value}"),
            Self::Inline(value) => write!(formatter, "{value}"),
        }
    }
}

impl fmt::Display for InlineValueExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InterfaceReceiver {
                ty,
                receiver,
                vtable,
                transfer,
            } => write!(
                formatter,
                "inline_interface_payload<{}>(local{}, vtable#{}, transfer={transfer})",
                ty.name(),
                receiver.0,
                vtable.0,
            ),
            Self::FromWord { ty, word } => {
                write!(formatter, "fromWord<{}>({word})", ty.name())
            }
            Self::CancellationToken { source, .. } => {
                write!(formatter, "cancellationToken(local{})", source.0)
            }
            Self::Use { ty, operand, mode } => {
                if *mode == InlineValueUseMode::Borrow {
                    write!(formatter, "{operand:?}: {}", ty.name())
                } else {
                    write!(formatter, "{mode:?} {operand:?}: {}", ty.name())
                }
            }
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::Coalesce { left, right, .. } => write!(formatter, "({left} ?? {right})"),
        }
    }
}

impl fmt::Display for EnumExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Use { enum_id, operand } => write!(formatter, "{operand:?}: enum#{}", enum_id.0),
            Self::Case(value) => write!(
                formatter,
                "enum#{}::case{}",
                value.enum_id.0, value.case_id.index
            ),
            Self::Call {
                enum_id,
                function,
                args,
                ..
            } => {
                write_call(formatter, *function, args)?;
                write!(formatter, ": enum#{}", enum_id.0)
            }
            Self::Coalesce {
                enum_id,
                left,
                right,
            } => write!(formatter, "({left} ?? {right}): enum#{}", enum_id.0),
        }
    }
}

impl fmt::Display for IntegerUnaryOp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IntegerUnaryOp::Negate => write!(formatter, "-"),
            IntegerUnaryOp::BitwiseNot => write!(formatter, "~"),
        }
    }
}

impl fmt::Display for IntegerBinaryOp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IntegerBinaryOp::Add => write!(formatter, "+"),
            IntegerBinaryOp::Subtract => write!(formatter, "-"),
            IntegerBinaryOp::Multiply => write!(formatter, "*"),
            IntegerBinaryOp::Divide => write!(formatter, "/"),
            IntegerBinaryOp::Remainder => write!(formatter, "%"),
            IntegerBinaryOp::ShiftLeft => write!(formatter, "<<"),
            IntegerBinaryOp::ShiftRight => write!(formatter, ">>"),
            IntegerBinaryOp::BitwiseAnd => write!(formatter, "&"),
            IntegerBinaryOp::BitwiseXor => write!(formatter, "^"),
            IntegerBinaryOp::BitwiseOr => write!(formatter, "|"),
        }
    }
}

impl fmt::Display for IntegerExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InlineWord(value) => write!(formatter, "inlineWord({value})"),
            Self::LastSystemCode => write!(formatter, "last_system_code: int64"),
            IntegerExpression::Use { ty, operand } => match operand {
                Operand::RegionLength(_) | Operand::RegionIndex { .. } => {
                    write!(formatter, "{operand}: {ty}")
                }
                Operand::CollectionIteratorPosition { .. } => write!(formatter, "{operand}: {ty}"),
                Operand::Scalar(ScalarValue::Integer(value)) => write!(formatter, "{value}: {ty}"),
                Operand::Constant { .. } => write!(formatter, "{operand}: {ty}"),
                Operand::Local(id) => write!(formatter, "local{}: {ty}", id.0),
                Operand::NullablePayload(id) => {
                    write!(formatter, "payload(local{}): {ty}", id.0)
                }
                Operand::Static(id) => write!(formatter, "static{}: {ty}", id.0),
                Operand::Property { object, property } => write!(
                    formatter,
                    "local{}->property{}: {ty}",
                    object.0, property.index
                ),
                Operand::Scalar(_) => write!(formatter, "<malformed scalar>: {ty}"),
                Operand::CollectionLength(local) => {
                    write!(formatter, "length(local{}): {ty}", local.0)
                }
                Operand::CollectionIndex {
                    collection, index, ..
                } => {
                    write!(formatter, "local{}[{index}]: {ty}", collection.0)
                }
                Operand::CollectionKeyAt {
                    index_span: _,
                    collection,
                    offset,
                } => {
                    write!(formatter, "key_at(local{}, {offset}): {ty}", collection.0)
                }
                Operand::MixedPayload { mixed, tag } => {
                    write!(formatter, "mixed_payload<{tag}>(local{}): {ty}", mixed.0)
                }
                Operand::StringIntrinsic(call) => write!(formatter, "{call}: {ty}"),
            },
            IntegerExpression::Unary {
                ty, op, operand, ..
            } => {
                write!(formatter, "({op}{operand}): {ty}")
            }
            IntegerExpression::Binary {
                ty,
                op,
                left,
                right,
                ..
            } => write!(formatter, "({left} {op} {right}): {ty}"),
            IntegerExpression::Convert {
                ty,
                value,
                boundary: None,
                ..
            } => write!(formatter, "convert<{ty}>({value}): {ty}"),
            IntegerExpression::Convert {
                ty,
                value,
                boundary: Some(boundary),
                ..
            } => write!(
                formatter,
                "convert<{ty}, {}>({value}): {ty}",
                boundary.short_name()
            ),
            IntegerExpression::FloatToInt { value, .. } => {
                write!(formatter, "Float::toInt({value}): int")
            }
            IntegerExpression::Call {
                ty, function, args, ..
            } => {
                write_call(formatter, *function, args)?;
                write!(formatter, ": {ty}")
            }
            IntegerExpression::Coalesce { ty, left, right } => {
                write!(formatter, "({left} ?? {right}): {ty}")
            }
            IntegerExpression::EnumBacking { enum_id, value } => {
                write!(formatter, "enum_backing<{:?}>({value})", enum_id)
            }
            IntegerExpression::CopyRegion {
                destination,
                source,
                ..
            } => write!(formatter, "region_copy({destination}, {source}): int"),
            IntegerExpression::Terminal { call, .. } => match call {
                TerminalCall::Operate {
                    operation,
                    first,
                    second,
                    text,
                } => write!(
                    formatter,
                    "terminal_operate(local{}, local{}, local{}, local{}): int",
                    operation.0, first.0, second.0, text.0
                ),
                TerminalCall::AwaitEvent {
                    generation,
                    wait,
                    cancellation,
                } => write!(
                    formatter,
                    "terminal_await_event(local{}, local{}, local{}): int",
                    generation.0, wait.0, cancellation.0
                ),
            },
        }
    }
}

impl fmt::Display for FloatBinaryOp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Add => "+",
            Self::Subtract => "-",
            Self::Multiply => "*",
            Self::Divide => "/",
        })
    }
}

impl fmt::Display for FloatExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Use { ty, operand } => match operand {
                Operand::RegionLength(_) | Operand::RegionIndex { .. } => {
                    write!(formatter, "{operand}: {ty}")
                }
                Operand::CollectionIteratorPosition { .. } => write!(formatter, "{operand}: {ty}"),
                Operand::Scalar(ScalarValue::Float(value)) => write!(formatter, "{value}: {ty}"),
                Operand::Constant { .. } => write!(formatter, "{operand}: {ty}"),
                Operand::Local(id) => write!(formatter, "local{}: {ty}", id.0),
                Operand::NullablePayload(id) => {
                    write!(formatter, "payload(local{}): {ty}", id.0)
                }
                Operand::Static(id) => write!(formatter, "static{}: {ty}", id.0),
                Operand::Property { object, property } => write!(
                    formatter,
                    "local{}->property{}: {ty}",
                    object.0, property.index
                ),
                Operand::Scalar(_) => write!(formatter, "<malformed scalar>: {ty}"),
                Operand::CollectionLength(local) => {
                    write!(formatter, "length(local{}): {ty}", local.0)
                }
                Operand::CollectionIndex {
                    collection, index, ..
                } => {
                    write!(formatter, "local{}[{index}]: {ty}", collection.0)
                }
                Operand::CollectionKeyAt {
                    index_span: _,
                    collection,
                    offset,
                } => {
                    write!(formatter, "key_at(local{}, {offset}): {ty}", collection.0)
                }
                Operand::MixedPayload { mixed, tag } => {
                    write!(formatter, "mixed_payload<{tag}>(local{}): {ty}", mixed.0)
                }
                Operand::StringIntrinsic(call) => write!(formatter, "{call}: {ty}"),
            },
            Self::Negate { ty, operand } => write!(formatter, "(-{operand}): {ty}"),
            Self::Binary {
                ty,
                op,
                left,
                right,
            } => write!(formatter, "({left} {op} {right}): {ty}"),
            Self::IntToFloat { value } => write!(formatter, "Int::toFloat({value}): float"),
            Self::Call {
                ty, function, args, ..
            } => {
                write_call(formatter, *function, args)?;
                write!(formatter, ": {ty}")
            }
            Self::Coalesce { ty, left, right } => {
                write!(formatter, "({left} ?? {right}): {ty}")
            }
        }
    }
}

impl fmt::Display for StringExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StringExpression::Literal(value) => {
                write!(formatter, "\"{}\"", escape_debug_string(value))
            }
            StringExpression::Constant { constant, value } => write!(
                formatter,
                "constant{}(\"{}\")",
                constant.0,
                escape_debug_string(value)
            ),
            StringExpression::Local(id) => write!(formatter, "local{}", id.0),
            StringExpression::NullableLocalAssumeNonNull(id) => {
                write!(formatter, "nonnull(local{})", id.0)
            }
            StringExpression::Property { object, property } => {
                write!(formatter, "local{}->property{}", object.0, property.index)
            }
            StringExpression::ErrorMessage(error) => write!(
                formatter,
                "error_message({})",
                Rvalue::error((**error).clone())
            ),
            StringExpression::Static(id) => write!(formatter, "static{}", id.0),
            StringExpression::MixedPayload(local) => {
                write!(formatter, "mixed_payload<string>(local{})", local.0)
            }
            StringExpression::Concat(parts) => {
                write!(formatter, "(")?;
                for (index, part) in parts.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, " . ")?;
                    }
                    write!(formatter, "{part}")?;
                }
                write!(formatter, ")")
            }
            StringExpression::Display(value) => write!(formatter, "display({value})"),
            StringExpression::Call { function, args, .. } => write_call(formatter, *function, args),
            StringExpression::Format(format) => write!(formatter, "format({format})"),
            StringExpression::Coalesce { left, right } => {
                write!(formatter, "({left} ?? {right})")
            }
            StringExpression::CollectionIndex {
                collection, index, ..
            } => {
                write!(formatter, "local{}[{index}]", collection.0)
            }
            StringExpression::CollectionKeyAt {
                index_span: _,
                collection,
                offset,
            } => {
                write!(formatter, "key_at(local{}, {offset})", collection.0)
            }
            StringExpression::Intrinsic(call) => write!(formatter, "{call}"),
            StringExpression::EnumBacking { enum_id, value } => {
                write!(formatter, "enum_backing<{:?}>({value})", enum_id)
            }
        }
    }
}

impl fmt::Display for NullableStringExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => formatter.write_str("null"),
            Self::String(value) => write!(formatter, "some({value})"),
            Self::Local(local) => write!(formatter, "local{}", local.0),
            Self::Property { object, property } => {
                write!(formatter, "local{}->property{}", object.0, property.index)
            }
            Self::Static(id) => write!(formatter, "static{}", id.0),
            Self::ReadLine { prompt, .. } => write!(formatter, "read_line({prompt})"),
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::NullSafeProperty { object, property } => {
                write!(formatter, "{object}?->property{}", property.index)
            }
            Self::NullSafeCall {
                object,
                function,
                args,
                ..
            } => {
                write!(formatter, "{object}?->")?;
                write_call(formatter, *function, args)
            }
            Self::EnumBacking { enum_id, value } => {
                write!(formatter, "nullable_enum_backing<{enum_id:?}>({value})")
            }
            Self::Coalesce { left, right } => write!(formatter, "({left} ?? {right})"),
            Self::DictionaryGet {
                collection, key, ..
            } => {
                write!(formatter, "local{}.get({key})", collection.0)
            }
            Self::Intrinsic(call) => write!(formatter, "{call}"),
        }
    }
}

impl fmt::Display for FormatArgument {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value(value) => write!(formatter, "{value}"),
            Self::String(value) => write!(formatter, "{value}"),
            Self::ClassDisplay(value) => write!(formatter, "class-display({value})"),
        }
    }
}

impl fmt::Display for FormatExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "plan[{} pieces]", self.pieces.len())?;
        write!(formatter, "(")?;
        for (index, argument) in self.arguments.iter().enumerate() {
            if index != 0 {
                write!(formatter, ", ")?;
            }
            write!(formatter, "{argument}")?;
        }
        write!(formatter, ")")
    }
}

impl fmt::Display for BoolExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CancellationRequested { source } => {
                write!(formatter, "cancellation requested local{}", source.0)
            }
            Self::NullableByteRegionIsPresent(value) => write!(formatter, "is_present({value})"),
            Self::NominalIs { local, target } => write!(formatter, "local{} is {target}", local.0),
            Self::Use { operand } => match operand {
                Operand::RegionLength(_) | Operand::RegionIndex { .. } => {
                    write!(formatter, "{operand}: bool")
                }
                Operand::CollectionIteratorPosition { .. } => write!(formatter, "{operand}: bool"),
                Operand::Scalar(ScalarValue::Bool(value)) => write!(formatter, "{value}: bool"),
                Operand::Constant { .. } => write!(formatter, "{operand}: bool"),
                Operand::Local(id) => write!(formatter, "local{}: bool", id.0),
                Operand::NullablePayload(id) => {
                    write!(formatter, "payload(local{}): bool", id.0)
                }
                Operand::Static(id) => write!(formatter, "static{}: bool", id.0),
                Operand::Property { object, property } => {
                    write!(
                        formatter,
                        "local{}->property{}: bool",
                        object.0, property.index
                    )
                }
                Operand::Scalar(_) => formatter.write_str("<malformed scalar>: bool"),
                Operand::CollectionLength(local) => {
                    write!(formatter, "length(local{}): bool", local.0)
                }
                Operand::CollectionIndex {
                    collection, index, ..
                } => {
                    write!(formatter, "local{}[{index}]: bool", collection.0)
                }
                Operand::CollectionKeyAt {
                    index_span: _,
                    collection,
                    offset,
                } => {
                    write!(formatter, "key_at(local{}, {offset}): bool", collection.0)
                }
                Operand::MixedPayload { mixed, tag } => {
                    write!(formatter, "mixed_payload<{tag}>(local{}): bool", mixed.0)
                }
                Operand::StringIntrinsic(call) => write!(formatter, "{call}: bool"),
            },
            Self::Compare { op, left, right } => write!(formatter, "{left} {op} {right}"),
            Self::StringCompare { op, left, right } => write!(formatter, "{left} {op} {right}"),
            Self::NullableStringCompare { op, left, right } => {
                write!(formatter, "{left} {op} {right}")
            }
            Self::ClassIdentityCompare {
                op,
                class,
                left,
                right,
            } => write!(
                formatter,
                "identity<class{}>(local{}) {op} local{}",
                class.0, left.0, right.0
            ),
            Self::NullableScalarIsPresent(value) => write!(formatter, "present({value})"),
            Self::NullableErrorIsPresent(value) => write!(
                formatter,
                "present({})",
                Rvalue::NullableInterface((**value).clone())
            ),
            Self::NullableClassIsPresent(value) => write!(formatter, "present({value})"),
            Self::ClassIs { value, target } => {
                write!(formatter, "class-is({value}, class#{})", target.0)
            }
            Self::NullableCollectionIsPresent(value) => {
                write!(formatter, "present(?collection#{})", value.collection().0)
            }
            Self::NullableSharedReferenceIsPresent(value) => {
                write!(formatter, "present({value})")
            }
            Self::NullableWeakReferenceIsPresent(value) => {
                write!(formatter, "present({value})")
            }
            Self::NullableWritableSharedReferenceIsPresent(value) => {
                write!(formatter, "present(?writable-shared<{}>)", value.payload())
            }
            Self::NullableWritableWeakReferenceIsPresent(value) => {
                write!(formatter, "present(?writable-weak<{}>)", value.payload())
            }
            Self::NullableSharedReferenceAccessIsPresent(value) => {
                write!(formatter, "present(?shared-access<{}>)", value.payload())
            }
            Self::NullableMixedIsPresent(value) => write!(formatter, "present({value})"),
            Self::NullablePayloadEnumIsPresent(value) => {
                write!(formatter, "present(?payload-enum#{})", value.ty().id.0)
            }
            Self::NullableFunctionIsPresent(value) => write!(formatter, "present({value})"),
            Self::NullableForeignAggregateIsPresent(value) => {
                write!(formatter, "present(?foreign-aggregate#{})", value.ty().id.0)
            }
            Self::PayloadEnumCompare { op, left, right } => {
                write!(formatter, "{left:?} {op} {right:?}")
            }
            Self::PayloadEnumIsCase {
                local,
                ty,
                case,
                nullable,
            } => write!(
                formatter,
                "{}payload-enum#{} local{} is case{}",
                if *nullable { "nullable " } else { "" },
                ty.id.0,
                local.0,
                case.index
            ),
            Self::NullablePayloadEnumCompare { op, left, right } => {
                write!(formatter, "{left:?} {op} {right:?}")
            }
            Self::MixedIs { mixed, tag } => write!(formatter, "{mixed} is {tag}"),
            Self::Not(condition) => write!(formatter, "!({condition})"),
            Self::Binary { op, left, right } => {
                write!(formatter, "({left}) {op} ({right})")
            }
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::Coalesce { left, right } => write!(formatter, "({left} ?? {right})"),
            Self::CollectionHas {
                collection, value, ..
            } => {
                write!(formatter, "local{}.has({value})", collection.0)
            }
            Self::CollectionIsEmpty { collection } => {
                write!(formatter, "local{}.isEmpty", collection.0)
            }
            Self::CollectionEqual { left, right } => {
                write!(formatter, "local{} == local{}", left.0, right.0)
            }
        }
    }
}

impl fmt::Display for NullableScalarExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InlineClaim { value, mode, .. } => write!(formatter, "{mode:?}({value})"),
            Self::Null(ty) => write!(formatter, "null: ?{ty}"),
            Self::TransferGroupKey { group, key } => {
                write!(
                    formatter,
                    "observed_transfer_key<{key:?}>(local{})",
                    group.0
                )
            }
            Self::Value(value) => write!(formatter, "some({value})"),
            Self::Local { local, .. } => write!(formatter, "local{}", local.0),
            Self::Property {
                object, property, ..
            } => {
                write!(formatter, "local{}->property{}", object.0, property.index)
            }
            Self::Static { id, .. } => write!(formatter, "static{}", id.0),
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::EnumBacking { enum_id, value } => {
                write!(formatter, "nullable_enum_backing<{enum_id:?}>({value})")
            }
            Self::TryConvert {
                ty,
                boundary,
                value,
            } => write!(
                formatter,
                "try_convert<{ty}, {}>({value})",
                boundary.short_name()
            ),
            Self::NullSafeProperty {
                object, property, ..
            } => {
                write!(formatter, "{object}?->property{}", property.index)
            }
            Self::NullSafeCall {
                object,
                function,
                args,
                ..
            } => {
                write!(formatter, "{object}?->")?;
                write_call(formatter, *function, args)
            }
            Self::Coalesce { left, right, .. } => write!(formatter, "({left} ?? {right})"),
            Self::DictionaryGet {
                collection, key, ..
            } => {
                write!(formatter, "local{}.get({key})", collection.0)
            }
            Self::CollectionIndexOf { collection, value } => {
                write!(formatter, "local{}.indexOf({value})", collection.0)
            }
            Self::Parse { ty, value } => write!(formatter, "parse::<{ty}>({value})"),
            Self::StringIntrinsic(call) => write!(formatter, "{call}"),
        }
    }
}

impl fmt::Display for StringIntrinsicCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "String::{}(", self.kind)?;
        for (index, argument) in self.args.iter().enumerate() {
            if index > 0 {
                formatter.write_str(", ")?;
            }
            write!(formatter, "{argument}")?;
        }
        write!(formatter, "): {}", self.result)
    }
}

impl fmt::Display for StringIntrinsicKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Hash => "hash",
            Self::GraphemeLength => "graphemeLength",
            Self::DisplayWidth => "displayWidth",
            Self::GraphemeBoundaryAfter => "graphemeBoundaryAfter",
            Self::TextBetween => "textBetween",
            Self::ByteLength => "byteLength",
            Self::IsEmpty => "isEmpty",
            Self::ToBytes => "toBytes",
            Self::Trim => "trim",
            Self::TrimStart => "trimStart",
            Self::TrimEnd => "trimEnd",
            Self::Lower => "lower",
            Self::Upper => "upper",
            Self::LowerFirst => "lowerFirst",
            Self::UpperFirst => "upperFirst",
            Self::Contains => "contains",
            Self::StartsWith => "startsWith",
            Self::EndsWith => "endsWith",
            Self::ContainsIgnoreCase => "containsIgnoreCase",
            Self::StartsWithIgnoreCase => "startsWithIgnoreCase",
            Self::EndsWithIgnoreCase => "endsWithIgnoreCase",
            Self::EqualsIgnoreCase => "equalsIgnoreCase",
            Self::IndexOf => "indexOf",
            Self::LastIndexOf => "lastIndexOf",
            Self::IndexOfIgnoreCase => "indexOfIgnoreCase",
            Self::LastIndexOfIgnoreCase => "lastIndexOfIgnoreCase",
            Self::CountOccurrences => "countOccurrences",
            Self::Replace => "replace",
            Self::Split => "split",
            Self::Join => "join",
            Self::Slice => "slice",
            Self::Repeat => "repeat",
            Self::PadStart => "padStart",
            Self::PadEnd => "padEnd",
            Self::FromBytes => "fromBytes",
            Self::AssertionQuote => "assertionQuote",
            Self::AssertionDifference => "assertionDifference",
            Self::AssertionBytesDifference => "assertionBytesDifference",
            Self::AssertionCountDifference => "assertionCountDifference",
            Self::AssertionErrorPresentation => "assertionErrorPresentation",
            Self::AssertionCollectionPresentation => "assertionCollectionPresentation",
        })
    }
}

impl fmt::Display for NullableClassExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Upcast { class, value } => {
                write!(formatter, "upcast ({value}) as ?class#{}", class.0)
            }
            Self::Null(class) => write!(formatter, "null: ?class#{}", class.0),
            Self::Class(value) => write!(formatter, "some({value})"),
            Self::SharedPayload { reference, .. } => {
                write!(formatter, "shared_payload({reference})")
            }
            Self::Local { local, .. } => write!(formatter, "local{}", local.0),
            Self::Property {
                object, property, ..
            } => {
                write!(formatter, "local{}->property{}", object.0, property.index)
            }
            Self::Call { function, args, .. } => write_call(formatter, *function, args),
            Self::NullSafeProperty {
                object, property, ..
            } => {
                write!(formatter, "{object}?->property{}", property.index)
            }
            Self::NullSafeCall {
                object,
                function,
                args,
                ..
            } => {
                write!(formatter, "{object}?->")?;
                write_call(formatter, *function, args)
            }
            Self::Coalesce { left, right, .. } => write!(formatter, "({left} ?? {right})"),
            Self::DictionaryGet {
                collection, key, ..
            } => {
                write!(formatter, "local{}.get({key})", collection.0)
            }
        }
    }
}

impl fmt::Display for CompareOp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompareOp::Equal => write!(formatter, "=="),
            CompareOp::NotEqual => write!(formatter, "!="),
            CompareOp::Less => write!(formatter, "<"),
            CompareOp::LessEqual => write!(formatter, "<="),
            CompareOp::Greater => write!(formatter, ">"),
            CompareOp::GreaterEqual => write!(formatter, ">="),
        }
    }
}

impl fmt::Display for BoolBinaryOp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BoolBinaryOp::And => write!(formatter, "&&"),
            BoolBinaryOp::Or => write!(formatter, "||"),
            BoolBinaryOp::Xor => write!(formatter, "xor"),
        }
    }
}

impl fmt::Display for Statement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Statement::SetDiagnosticSite { span } => {
                write!(
                    formatter,
                    "diagnostic_site {}:{}..{}",
                    span.source.0, span.start, span.end
                )
            }
            Self::CompletePendingRequest {
                request, outcome, ..
            } => write!(
                formatter,
                "complete_pending_request local{} local{}",
                request.0, outcome.0
            ),
            Self::EndBorrow { local } => write!(formatter, "end_borrow local{}", local.0),
            Self::AssignRegionIndex {
                region,
                index,
                value,
                ..
            } => write!(formatter, "region local{}[{index}] = {value}", region.0),
            Self::CopyWithinByteRegion {
                region,
                offset,
                length,
                destination,
                ..
            } => write!(
                formatter,
                "region_copy_within local{} ({offset}, {length}) -> {destination}",
                region.0
            ),
            Statement::CoreCollection {
                collection,
                operation,
            } => write!(
                formatter,
                "core-collection local{} {operation:?}",
                collection.0
            ),
            Self::AdvanceCollectionIterator { receiver, vtable } => write!(
                formatter,
                "advance_collection_iterator local{} vtable#{}",
                receiver.0, vtable.0
            ),
            Statement::BindClosureEnvironment {
                environment,
                bindings,
            } => write!(
                formatter,
                "bind closure-environment local{} [{}]",
                environment.0,
                bindings
                    .iter()
                    .map(|(field, local)| format!("field#{}=>local{}", field.0, local.0))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Statement::AssignLocal { target, value } => {
                write!(formatter, "local{} = {value}", target.0)
            }
            Statement::AssignLocalGroup { targets, value } => {
                write!(formatter, "group [")?;
                for (index, target) in targets.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, ", ")?;
                    }
                    write!(formatter, "local{}", target.0)?;
                }
                write!(formatter, "] = {value}")
            }
            Statement::BindPayloadEnumFields {
                source,
                case,
                targets,
                ..
            } => {
                write!(formatter, "bind case{} local{} -> [", case.index, source.0)?;
                for (index, target) in targets.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, ", ")?;
                    }
                    write!(formatter, "local{}", target.0)?;
                }
                write!(formatter, "]")
            }
            Statement::MatchResultPlan {
                mode,
                result,
                arms,
                merge,
                ..
            } => write!(
                formatter,
                "match {:?} local{} arms [{}] -> block{}",
                mode,
                result.0,
                arms.iter()
                    .map(|arm| match arm.guard {
                        Some(guard) => format!("block{}=>block{}", guard.0, arm.binding.0),
                        None => format!("block{}", arm.binding.0),
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
                merge.0
            ),
            Statement::ControlFlowPlan(plan) => write!(formatter, "{plan}"),
            Statement::EchoStringLiteral(value) => {
                write!(formatter, "echo \"{}\"", escape_debug_string(value))
            }
            Statement::EchoString(value) => write!(formatter, "echo {value}"),
            Statement::CallVoid { function, args, .. }
            | Statement::CallBorrowed { function, args, .. } => {
                write_call(formatter, *function, args)
            }
            Statement::CallNullSafe {
                object,
                function,
                args,
                ..
            } => {
                write!(formatter, "null_safe {object} -> ")?;
                write_call(formatter, *function, args)
            }
            Statement::Printf(format) => write!(formatter, "printf {format}"),
            Statement::WriteStderr(value) => write!(formatter, "write_stderr({value})"),
            Statement::AssignProperty {
                object,
                property,
                value,
                kind,
                ..
            } => write!(
                formatter,
                "{kind:?} local{}->property{} = {value}",
                object.0, property.index,
            ),
            Statement::AssignStatic { target, value } => {
                write!(formatter, "static{} = {value}", target.0)
            }
            Statement::DropClass {
                local,
                class,
                runs_destructor,
            } => write!(
                formatter,
                "drop class#{} local{}{}",
                class.0,
                local.0,
                if *runs_destructor {
                    ""
                } else {
                    " without destructor"
                }
            ),
            Statement::CleanupConstructorPhase { object, class } => {
                write!(
                    formatter,
                    "cleanup constructor class#{} local{}",
                    class.0, object.0
                )
            }
            Statement::DropSharedReference {
                local,
                payload: class,
            } => {
                write!(formatter, "drop shared<{class}> local{}", local.0)
            }
            Statement::DropWeakReference {
                local,
                payload: class,
            } => {
                write!(formatter, "drop weak<{class}> local{}", local.0)
            }
            Statement::DropWritableSharedReference { local, payload } => {
                write!(
                    formatter,
                    "drop writable-shared<{payload}> local{}",
                    local.0
                )
            }
            Statement::DropWritableWeakReference { local, payload } => {
                write!(formatter, "drop writable-weak<{payload}> local{}", local.0)
            }
            Statement::DropSharedReferenceAccess {
                local,
                payload,
                writable,
            } => write!(
                formatter,
                "drop {}-shared-access<{payload}> local{}",
                if *writable { "writable" } else { "readonly" },
                local.0
            ),
            Statement::DropString { local } => write!(formatter, "drop string local{}", local.0),
            Statement::DropMixed { local } => write!(formatter, "drop mixed local{}", local.0),
            Statement::EnsureErrorOrigin { error, origin } => write!(
                formatter,
                "ensure origin#{} on error local{}",
                origin.0, error.0
            ),
            Statement::ExtractErrorObject {
                target,
                error,
                descriptor,
            } => write!(
                formatter,
                "extract error#{} local{} -> local{}",
                descriptor.0, error.0, target.0
            ),
            Statement::TakeProperty {
                target,
                object,
                property,
            } => write!(
                formatter,
                "take local{}.property#{} -> local{}",
                object.0, property.index, target.0
            ),
            Statement::DropError { local } => write!(formatter, "drop Error local{}", local.0),
            Statement::CollectionAdd {
                collection, value, ..
            } => {
                write!(formatter, "local{}.add({value})", collection.0)
            }
            Statement::CollectionSet {
                index_span: _,
                collection,
                key,
                value,
            } => write!(formatter, "local{}.set({key}, {value})", collection.0),
            Statement::AssignCollectionIndex {
                index_span: _,
                positional: _,
                collection,
                index,
                value,
            } => write!(formatter, "local{}[{index}] = {value}", collection.0),
            Statement::CollectionClear {
                collection,
                collection_type,
            } => write!(
                formatter,
                "clear collection#{} local{}",
                collection_type.0, collection.0
            ),
            Statement::DropCollection { local, collection } => {
                write!(
                    formatter,
                    "drop collection#{} local{}",
                    collection.0, local.0
                )
            }
            Statement::DropPayloadEnum {
                local,
                ty,
                nullable,
            } => write!(
                formatter,
                "drop {}payload-enum#{} local{}",
                if *nullable { "nullable " } else { "" },
                ty.id.0,
                local.0
            ),
            Statement::DropFunction {
                local,
                function_type,
                nullable,
            } => write!(
                formatter,
                "drop {}function-type#{} local{}",
                if *nullable { "nullable " } else { "" },
                function_type.0,
                local.0
            ),
            Statement::Pointer {
                target, operation, ..
            } => {
                if let Some(target) = target {
                    write!(formatter, "local{} = ", target.0)?;
                }
                match operation {
                    PointerOperation::Read {
                        pointer,
                        ty,
                        aligned,
                    } => write!(
                        formatter,
                        "pointer_read<{ty}{}>(local{})",
                        if *aligned { "" } else { ", unaligned" },
                        pointer.0
                    ),
                    PointerOperation::Write {
                        pointer,
                        value,
                        aligned,
                    } => write!(
                        formatter,
                        "pointer_write{}(local{}, {value})",
                        if *aligned { "" } else { "_unaligned" },
                        pointer.0
                    ),
                    PointerOperation::Offset {
                        pointer,
                        count,
                        scale,
                    } => write!(
                        formatter,
                        "pointer_offset(local{}, {count} * {scale})",
                        pointer.0
                    ),
                    PointerOperation::Address { pointer } => {
                        write!(formatter, "pointer_address(local{})", pointer.0)
                    }
                    PointerOperation::FromAddress { address } => {
                        write!(formatter, "pointer_from_address({address})")
                    }
                    PointerOperation::CEntryAddress { function } => {
                        write!(formatter, "c_entry_address(function{})", function.0)
                    }
                    PointerOperation::CreateHandle { value } => {
                        write!(formatter, "create_handle({value})")
                    }
                    PointerOperation::FromHandle {
                        handle,
                        ty,
                        reclaim,
                    } => write!(
                        formatter,
                        "{}_handle<{ty}>(local{})",
                        if *reclaim { "reclaim" } else { "borrow" },
                        handle.0
                    ),
                    PointerOperation::ForeignRange {
                        pointer,
                        length,
                        stride,
                        align,
                    } => write!(
                        formatter,
                        "foreign_range(local{}, {length} * {stride} @{align})",
                        pointer.0
                    ),
                    PointerOperation::AddressOf { place, offset } => {
                        write!(formatter, "pointer_to({place} @{offset})")
                    }
                    PointerOperation::RegionData { region, align } => {
                        write!(
                            formatter,
                            "region_pointer(local{}, empty @{align})",
                            region.0
                        )
                    }
                    PointerOperation::ForeignStringData { string } => {
                        write!(formatter, "foreign_string_pointer(local{})", string.0)
                    }
                    PointerOperation::ReadForeignString { pointer, encoding } => write!(
                        formatter,
                        "read_foreign_string<{}>(local{})",
                        encoding.short_name(),
                        pointer.0
                    ),
                }
            }
            Statement::HostRecord {
                target,
                size,
                align,
            } => write!(
                formatter,
                "local{} = host_record({size} @{align})",
                target.0
            ),
            Statement::RegionSlot {
                record,
                slot,
                access,
            } => {
                let place = format!(
                    "slot<{:?}{}>(local{}, @{})",
                    slot.value.kind,
                    if slot.value.nullable { "?" } else { "" },
                    record.0,
                    slot.offset
                );
                match access {
                    SlotAccess::Load => write!(formatter, "local{} = {place}", slot.value.local.0),
                    SlotAccess::Store => write!(formatter, "{place} = local{}", slot.value.local.0),
                }
            }
            Statement::CallHost {
                host,
                operation,
                arguments,
                results,
            } => {
                let record = |record: &Option<LocalId>| match record {
                    Some(local) => format!("local{}", local.0),
                    None => "null".to_string(),
                };
                write!(
                    formatter,
                    "call_host({}, {operation}, {}, {})",
                    host.map_or_else(|| "attached".to_string(), |host| format!("local{}", host.0)),
                    record(arguments),
                    record(results)
                )
            }
            Statement::ForeignField {
                aggregate,
                offset,
                access,
                ..
            } => match access {
                ForeignFieldAccess::Read { target } => write!(
                    formatter,
                    "local{} = foreign_field({aggregate}, @{offset})",
                    target.0
                ),
                ForeignFieldAccess::Write {
                    value,
                    copied_elements: None,
                } => write!(formatter, "foreign_field({aggregate}, @{offset}) = {value}"),
                ForeignFieldAccess::Write {
                    value,
                    copied_elements: Some(length),
                } => write!(
                    formatter,
                    "foreign_field({aggregate}, @{offset}) = copy_elements({value}, {length})"
                ),
                ForeignFieldAccess::Region { target, length } => write!(
                    formatter,
                    "local{} = foreign_field_region({aggregate}, @{offset}, {length})",
                    target.0
                ),
            },
            Statement::ForeignCall {
                function,
                args,
                target,
                ..
            } => {
                if let Some(target) = target {
                    write!(formatter, "local{} = ", target.0)?;
                }
                let args = args
                    .iter()
                    .map(|local| format!("local{}", local.0))
                    .collect::<Vec<_>>()
                    .join(", ");
                match &function.callee {
                    ForeignCallee::Symbol { symbol, library } => {
                        write!(formatter, "foreign_call {symbol}({args})")?;
                        if let Some(library) = library {
                            write!(formatter, " in {library}")?;
                        }
                    }
                    ForeignCallee::Pointer(pointer) => {
                        write!(formatter, "foreign_call *local{}({args})", pointer.0)?;
                    }
                }
                if let Some(source) = function.system_code {
                    write!(formatter, " capturing {source:?}")?;
                }
                Ok(())
            }
            Statement::DropInlineValue {
                local,
                ty,
                nullable,
            } => write!(
                formatter,
                "drop {}{} local{}",
                if *nullable { "nullable " } else { "" },
                ty.name(),
                local.0
            ),
        }
    }
}

impl fmt::Display for ControlFlowPlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RetainedSources(plan) => write!(
                formatter,
                "retained sources returns {:?} constructs {:?} independent {:?} promotions {:?} stores {:?} exceptional stores {:?} returned selectors {:?}",
                plan.returns, plan.constructs, plan.independent_parameters, plan.promotions,
                plan.stores, plan.exceptional_stores, plan.returned_selectors
            ),
            Self::PublicForeach(plan) => write!(
                formatter,
                "public foreach source {:?} cursor {:?} element {:?} calls {:?} header {:?} body {:?} update {:?} exit {:?}",
                plan.source,
                plan.cursor,
                plan.value_binding,
                plan.calls,
                plan.header,
                plan.body,
                plan.update,
                plan.exit
            ),
            Self::CoreValue(plan) => write!(
                formatter,
                "core {:?} local{} interface#{} slot{} {:?} result local{} block{} -> block{}",
                plan.operation,
                plan.receiver.0,
                plan.interface.0,
                plan.slot,
                plan.target,
                plan.result.0,
                plan.call.0,
                plan.success.0
            ),
            Self::ElementDuplication(plan) => write!(
                formatter,
                "duplicate local{} -> local{} block{} call block{} exit block{}",
                plan.source.0, plan.result.0, plan.entry.0, plan.call.0, plan.exit.0
            ),
            Self::CollectionBuild(plan) => write!(
                formatter,
                "fill local{} from local{} count local{} block{}..block{}",
                plan.output.0, plan.source.0, plan.count.0, plan.header.0, plan.exit.0
            ),
            Self::Assertion(plan) => write!(
                formatter,
                "assert {:?}{} block{} success block{} failure block{} error local{}",
                plan.matcher,
                if plan.negated { " (negated)" } else { "" },
                plan.setup.0,
                plan.success.0,
                plan.failure.0,
                plan.error.0,
            ),
            Self::Given(plan) => write!(
                formatter,
                "given {:?} setup block{}..block{} predicates [{}] condition block{} false {}",
                plan.attachment,
                plan.setup_entry.0,
                plan.setup_exit.0,
                plan.predicates
                    .iter()
                    .map(|predicate| format!("block{}", predicate.block.0))
                    .collect::<Vec<_>>()
                    .join(", "),
                plan.condition.0,
                plan.gate_failed
                    .map(|block| format!("block{}", block.0))
                    .unwrap_or_else(|| "none".to_string())
            ),
            Self::When(plan) => write!(
                formatter,
                "when {:?} local{} branches [{}] -> block{}",
                plan.ownership,
                plan.result.0,
                plan.branches
                    .iter()
                    .map(|block| format!("block{}", block.0))
                    .collect::<Vec<_>>()
                    .join(", "),
                plan.merge.0
            ),
            Self::DoWhile(plan) => write!(
                formatter,
                "do block{} while block{} -> block{}",
                plan.body.0, plan.condition.0, plan.exit.0
            ),
            Self::Foreach(plan) => write!(
                formatter,
                "foreach {} local{} as {} -> local{} (index local{}, body block{}, update block{})",
                match plan.projection {
                    ForeachProjection::Main => "values",
                    ForeachProjection::Keys => "keys projection",
                    ForeachProjection::Values => "values projection",
                },
                plan.collection.0,
                match plan.iteration_kind {
                    ForeachIterationKind::ValueOnly => "Value Only",
                    ForeachIterationKind::SequenceIndex => "Sequence Index",
                    ForeachIterationKind::DictionaryKey => "Dictionary Key",
                },
                plan.value_binding.0,
                plan.index.0,
                plan.body.0,
                plan.update.0,
            ),
            Self::Finalizer(plan) => write!(
                formatter,
                "finalizer{} {:?} block{}..block{} exits [{}] replacements [{}]",
                plan.id.0,
                plan.attachment,
                plan.entry.0,
                plan.completion.0,
                plan.exits
                    .iter()
                    .map(|exit| format!("{:?}:block{}", exit.kind, exit.source.0))
                    .collect::<Vec<_>>()
                    .join(", "),
                plan.replacements
                    .iter()
                    .map(|replacement| format!(
                        "block{} error local{} cases [{}]",
                        replacement.source.0,
                        replacement.replacement_error.0,
                        replacement
                            .cases
                            .iter()
                            .map(|case| format!(
                                "{}:block{} drop {}",
                                case.pending_exit,
                                case.entry.0,
                                case.dropped_payload
                                    .map(|local| format!("local{}", local.0))
                                    .unwrap_or_else(|| "none".to_string())
                            ))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            Self::ListAlgorithm(plan) => write!(
                formatter,
                "list {:?} collection#{} local{} callback function-type#{} local{} {:?} count local{} index local{} blocks {}:{}:{}:{}:{} -> block{}",
                plan.kind,
                plan.source_collection.0,
                plan.source.0,
                plan.callback_type.0,
                plan.callback.0,
                plan.callback_access,
                plan.count.0,
                plan.index.0,
                plan.setup.0,
                plan.header.0,
                plan.body.0,
                plan.callback_success.0,
                plan.update.0,
                plan.exit.0,
            ),
        }
    }
}

impl fmt::Display for Terminator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Terminator::Return(operand) => write!(formatter, "return {operand}"),
            Terminator::ReturnVoid => write!(formatter, "return"),
            Terminator::Panic { message, .. } => write!(formatter, "panic {message}"),
            Terminator::Unreachable => write!(formatter, "unreachable"),
            Terminator::Jump(target) => write!(formatter, "jump block{}", target.0),
            Terminator::Branch {
                condition,
                then_block,
                else_block,
            } => write!(
                formatter,
                "branch {condition} -> block{}, block{}",
                then_block.0, else_block.0
            ),
            Terminator::CheckedCall {
                function,
                args,
                result,
                error,
                success,
                failure,
                ..
            } => {
                write!(formatter, "checked ")?;
                write_call(formatter, *function, args)?;
                write!(
                    formatter,
                    " -> {}error local{}, block{}, block{}",
                    result
                        .map(|local| format!("local{}, ", local.0))
                        .unwrap_or_default(),
                    error.0,
                    success.0,
                    failure.0
                )
            }
            Terminator::IndirectCall {
                callee,
                args,
                result,
                continuation,
                ..
            } => write!(
                formatter,
                "indirect {callee}({}) -> {}block{}",
                args.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                result
                    .map(|local| format!("local{}, ", local.0))
                    .unwrap_or_default(),
                continuation.0
            ),
            Terminator::CheckedIndirectCall {
                callee,
                args,
                result,
                error,
                success,
                failure,
                ..
            } => write!(
                formatter,
                "checked indirect {callee}({}) -> {}error local{}, block{}, block{}",
                args.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                result
                    .map(|local| format!("local{}, ", local.0))
                    .unwrap_or_default(),
                error.0,
                success.0,
                failure.0
            ),
            Terminator::CheckedConstruct {
                class,
                constructor,
                args,
                result,
                error,
                success,
                failure,
                ..
            } => {
                write!(formatter, "checked construct class#{} with ", class.0)?;
                write_call(formatter, *constructor, args)?;
                write!(
                    formatter,
                    " -> local{}, error local{}, block{}, block{}",
                    result.0, error.0, success.0, failure.0
                )
            }
            Terminator::CheckedIo {
                operation,
                result,
                error,
                success,
                failure,
                ..
            } => write!(
                formatter,
                "checked io {operation:?} -> {}error local{}, block{}, block{}",
                result
                    .map(|local| format!("local{}, ", local.0))
                    .unwrap_or_default(),
                error.0,
                success.0,
                failure.0
            ),
            Terminator::CheckedDeadlineFromNow {
                duration,
                result,
                error,
                success,
                failure,
                ..
            } => write!(
                formatter,
                "checked deadline from-now local{} -> {:?}, error local{}, block{}, block{}",
                duration.0, result, error.0, success.0, failure.0
            ),
            Terminator::CheckedCancellationRequest {
                source,
                error,
                success,
                failure,
                ..
            } => write!(
                formatter,
                "checked cancellation request local{} -> error local{}, block{}, block{}",
                source.0, error.0, success.0, failure.0
            ),
            Terminator::ErrorSwitch {
                error,
                cases,
                fallback,
            } => write!(
                formatter,
                "switch error local{} [{}] fallback block{}",
                error.0,
                cases
                    .iter()
                    .map(|(descriptor, block)| format!("error#{}=>block{}", descriptor.0, block.0))
                    .collect::<Vec<_>>()
                    .join(", "),
                fallback.0
            ),
            Terminator::PropagateError { error } => {
                write!(formatter, "propagate error local{}", error.0)
            }
        }
    }
}

fn escape_debug_string(value: &str) -> String {
    value.escape_default().collect()
}

fn write_call<T: fmt::Display>(
    formatter: &mut fmt::Formatter<'_>,
    function: FunctionId,
    args: &[T],
) -> fmt::Result {
    write!(formatter, "call function{}(", function.0)?;
    for (index, arg) in args.iter().enumerate() {
        if index > 0 {
            write!(formatter, ", ")?;
        }
        write!(formatter, "{arg}")?;
    }
    write!(formatter, ")")
}
